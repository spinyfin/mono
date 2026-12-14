//! `CodexDriver` — OpenAI Codex agent driver.
//!
//! Implements spawn + Boss-owned per-run `CODEX_HOME` provisioning and the
//! native rollout-JSONL progress normaliser (`codex exec` writes
//! `CODEX_HOME/sessions/**/rollout-*.jsonl` unconditionally; the driver
//! tails that file rather than reading `--json` stdout — see
//! `progress_observation_wiring`).
//!
//! See `tools/boss/docs/designs/codex-as-a-first-class-agent-driver.md`
//! (T-11 / capability declaration) and
//! `tools/boss/docs/investigations/ghostty-codex-pane-viability.md` Q2 for
//! the pane-launch buffered-tty footgun this spawn line closes.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(test)]
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use boss_codex_auth::{
    AuthSnapshot, adopt_refresh_if_newer, resolve_operator_auth_path, snapshot_auth_into_codex_home,
};
use boss_engine_codex_hook_trust::{
    ArmRequest, CommandHookSpec, HookEvent, arm_and_attest, sha256_hex_prefixed, write_attestation_file,
};
use boss_engine_codex_rollout::flatten_tool_output_text;
use boss_engine_structured_output::StructuredOutputKind;
use boss_engine_structured_output::fallback::{FallbackCandidate, json_object_candidates};
use boss_protocol::{EffortLevel, NormalizeError, PaneMonitorSpec, ReasoningMode, ReviewModelTier, WorkerEvent};
use boss_ssh_transport::shell_quote;
use serde::{Deserialize, Serialize};

mod decision;
mod guard_chain;
use crate::guard_python;

pub mod guard_trace;
mod pane_monitor;
mod progress;

/// Prefix of the assistant turn the Codex progress normaliser emits for a
/// rollout's fatal error. Shared with fatal-boundary recovery so the two
/// cannot drift apart.
pub const FATAL_ERROR_PREFIX: &str = "Codex reported a fatal error:";
mod review_guide_guard;
pub use review_guide_guard::{review_guide_allow_rules, review_guide_deny_rules};
mod reviewer_publish_guard;
mod rollout_calls;
mod tool_surface_guard;

use guard_trace::{GUARD_TRACE_SHIM_FILENAME, GUARD_TRACE_SHIM_SCRIPT, guard_trace_path, wrapper_body};
#[cfg(test)]
pub(crate) use review_guide_guard::with_review_guide_command as codex_review_guide_guard_script_for_test;
pub(crate) use review_guide_guard::{codex_review_guide_guard_script, with_source_reads};
pub(crate) use reviewer_publish_guard::codex_reviewer_publish_guard_script;
pub(crate) use tool_surface_guard::codex_tool_surface_guard_script;

use crate::transcript_store::{
    durable_sessions_dir, durable_transcript_containment_root, provision_durable_sessions, transcript_store_root,
};
use progress::{CodexRolloutProgressSession, CodexTranscriptSession, normalize_rollout, verified_sessions_root};

use super::claude::{
    BOSS_LAUNCH_GUARD_COMMAND, PR_REDIRECT_GUARD_COMMAND, PR_REDIRECT_REVISION_ENV,
    REVIEWER_STATIC_ANALYSIS_GUARD_COMMAND, REVISION_PR_GUARD_COMMAND,
};
use super::{
    AgentDriver, AgentJsonlFileIngress, Capability, CapabilitySet, DriverDescriptor, DriverRuntimeState, EnvDirective,
    InterruptDelivery, InterruptGesture, InterruptPlan, LaunchOptions, MidTurnPaneInput, ModelMenu,
    PermissionArtifacts, PermissionInput, PrUrlCaptureFeed, ProbeDelivery, ProgressFidelity, ProgressIngress,
    ProgressObservationConfig, ProgressSessionConfig, ProgressSessionNormalizer, ReapDelivery, SpawnPlan, SpawnRequest,
    StopDelivery, StructuredOutputArtifacts, StructuredOutputRequest, ToolUseInterceptionConfig,
    ToolUseInterceptionWiring, TranscriptSessionNormalizer, TurnEnd, TurnEndEvidence, WorkerErrorClass, WorkerKind,
    WorkerProcessLifetime, default_structured_output_wiring,
};

/// Marker prefix on a [`WorkerEvent::Notification`] message emitted by this
/// driver's rollout progress session when a `command_execution` item
/// started (`item.started` / a rollout `function_call`) but never observed a
/// completion (`item.completed` / `function_call_output`) before its turn
/// boundary — reproduced in probe 6 of the exit-code investigation: a shell
/// command that outlives the model's chosen `yield_time_ms` with no further
/// polling leaves `turn.completed` firing (and `codex exec` exiting 0) with
/// no completion record for that command anywhere.
///
/// The engine's `codex_unobserved_command` module matches on this literal
/// prefix to stage the signal for `WorkerCompletionHandler`, which files an
/// attention item and refuses the worker's `no-changes-needed` claim for the
/// rest of the run.
pub const UNOBSERVED_COMMAND_MARKER: &str = "[codex-unobserved-command]";

/// Render the notification message for one abandoned `command_execution`:
/// [`UNOBSERVED_COMMAND_MARKER`], a single space, then the bare command
/// verbatim — nothing else. Deliberately terse (no embedded explanatory
/// prose) so the engine-side consumer can recover the exact command with a
/// plain `strip_prefix` + trim; a command can itself contain colons or other
/// punctuation a more descriptive template might be split on ambiguously.
pub(crate) fn unobserved_command_notification(command: &str) -> String {
    format!("{UNOBSERVED_COMMAND_MARKER} {command}")
}

/// Marker prefix on a [`WorkerEvent::Notification`] carrying this turn's
/// `PreToolUse` guard activity: how many guards ran, what they decided, and
/// the reason head of every block or guard failure.
///
/// This is the answer to "did the guard fire for this execution?", which had
/// no answer at all on the Codex path before — Codex's rollout carries no hook
/// record, so an approved guard left no trace anywhere. Records come from
/// [`guard_trace`]'s per-run JSONL, written by the shim every materialised
/// guard is invoked through.
pub const GUARD_TRACE_MARKER: &str = "[codex-guard-trace]";

/// Marker prefix on a [`WorkerEvent::Notification`] emitted when tool calls
/// have run and **no** guard invocation has been recorded for this run at all.
///
/// That is the observable signature of Codex's documented silent fail-open:
/// an untrusted hook is skipped with no stream event, and a handler that
/// cannot be executed produces no diagnostic. Both leave a run that looks
/// healthy while every guardrail is inert. Boss asserts in the worker prompt
/// that pushes are blocked, so this condition is a defect signal, not
/// bookkeeping.
///
/// Fires on either of two conditions, both meaning "guardrails not enforced":
///
/// - the armed guard chain is no longer on disk with the bytes Boss attested
///   ([`guard_chain`]), checked at every turn boundary. This is the condition a
///   long-lived session needs and a one-turn-per-process run never could:
///   arming happens once, and a session outlives it by hours;
/// - no guard invocation has been recorded for the run at all, while tool calls
///   ran. Kept run-scoped rather than per-turn because a code-mode cell that
///   invokes no inner tool fires no `PreToolUse` and would otherwise alarm on
///   every quiet turn — see `CodexRolloutProgressSession::guard_records_seen`.
pub const GUARDS_SILENT_MARKER: &str = "[codex-guards-silent]";

/// Render the guard-activity notification for one turn.
pub(crate) fn guard_trace_notification(summary: &guard_trace::GuardTraceSummary) -> String {
    format!("{GUARD_TRACE_MARKER} {}", guard_trace::render_summary(summary))
}

/// Render the notification for a run whose tool calls have produced no guard
/// record at all. `observed` is the number of tool calls seen in the rollout.
pub(crate) fn guards_silent_notification(observed: usize) -> String {
    format!(
        "{GUARDS_SILENT_MARKER} {observed} tool call(s) ran this turn and no PreToolUse guard \
         invocation has been recorded for this run; Boss's Codex guardrails may be disarmed (hook trust \
         stale, guard handler unexecutable, or hooks not reached). Treat command guardrails as \
         unenforced until this is explained."
    )
}

/// Render the notification for a run whose armed guard chain is no longer on
/// disk as attested.
///
/// Distinct from [`guards_silent_notification`] in detail only — same marker,
/// so the engine routes both to the same counter and the same `error` line —
/// because the operator action differs: this one names a chain that *was*
/// verified at arming and has since changed underneath a live session, and it
/// is true whether or not the turn happened to run a tool call.
pub(crate) fn guard_chain_broken_notification(detail: &str) -> String {
    format!(
        "{GUARDS_SILENT_MARKER} the armed PreToolUse guard chain is no longer intact on disk: \
         {detail}. Codex skips a hook it cannot execute silently and fails open, so every command \
         guardrail this run believes it has — push/PR redirection, the Boss-launch gate, the \
         checkleft pre-push gate, the data-directory gate — must be treated as unenforced from now on."
    )
}

// ---------------------------------------------------------------------------
// Codex model / effort menu
// ---------------------------------------------------------------------------
//
// Sourced from `codex debug models` on codex-cli 0.153.4 (2026-09-08). Catalog
// snapshot in CLI priority order (visibility=list unless marked hidden):
//
//   gpt-6-astra               default=medium  levels=low,medium,high,xhigh,max,ultra
//   gpt-reserve               (hidden) default=medium  levels=low,medium,high,xhigh,max
//   gpt-5.6-sol               default=low     levels=low,medium,high,xhigh,max,ultra
//   gpt-5.6-terra             default=medium  levels=low,medium,high,xhigh,max,ultra
//   gpt-5.6-luna              default=medium  levels=low,medium,high,xhigh,max
//   gpt-5.5                   default=medium  levels=low,medium,high,xhigh
//   gpt-5.3-codex-spark       default=high    levels=low,medium,high,xhigh
//   codex-auto-review         (hidden) default=medium  levels=low,medium,high,xhigh,max
//
// Re-captured on codex-cli 0.160.1 (2026-10-06): every slug above is still
// listed with the same `tool_mode` (`code_mode_only` for the selected
// `gpt-6-astra`); the catalog gained `gpt-6.1-sol` (priority 1), `gpt-6-sol`
// and `gpt-6-luna` above/around astra, which stays at priority 2. The engine
// effort policy selects Sol automatically for eligible work, per the configured share.
//
// `ModelMenu` is static function pointers today, so this is a baked snapshot
// rather than a live `codex debug models` parse. Per-model effort filtering
// (only expose rungs the *selected* model supports) is follow-on work under
// the ModelAndEffortMenu gap — Boss's five [`EffortLevel`]s already fit
// inside every listed model's ladder, and `ultra` has no [`EffortLevel`] to
// map from (see [`ModelMenu::effort_value_for_level`]).

mod sol_preflight {
    //! Verify the installed CLI advertises Sol before selecting it. Never fall back.
    use anyhow::{Context, Result};
    pub const SOL_MODEL: &str = "gpt-6.1-sol";

    pub async fn validate_sol_available() -> Result<()> {
        tokio::task::spawn_blocking(|| {
            let output = boss_command_runner::output_blocking_timeout(
                std::process::Command::new(super::resolve_codex_bin()).args(["debug", "models", "--bundled"]),
                std::time::Duration::from_secs(10),
            )
            .context("Cannot select gpt-6.1-sol: unable to read the installed Codex model catalog")?;
            anyhow::ensure!(
                output.status.success(),
                "Cannot select gpt-6.1-sol: Codex model catalog failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            validate_catalog(&output.stdout)
        })
        .await
        .context("Codex Sol capability check failed")?
    }

    fn validate_catalog(bytes: &[u8]) -> Result<()> {
        let catalog: serde_json::Value =
            serde_json::from_slice(bytes).context("Cannot select gpt-6.1-sol: invalid Codex model catalog")?;
        let supported = catalog["models"].as_array().is_some_and(|models| {
            models.iter().any(|model| {
                model["slug"] == SOL_MODEL
                    && ["low", "medium", "high", "xhigh", "max"].iter().all(|level| {
                        model["supported_reasoning_levels"]
                            .as_array()
                            .is_some_and(|levels| levels.iter().any(|entry| entry["effort"] == *level))
                    })
            })
        });
        anyhow::ensure!(
            supported,
            "Cannot select gpt-6.1-sol: the installed Codex CLI does not advertise Sol with the required effort levels; update Codex or set the Sol share to 0% (launches not yet started will then fall back to Astra)"
        );
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn pinned_codex_catalog_advertises_the_exact_sol_model() {
            let binary =
                std::path::PathBuf::from(std::env::var_os("BOSS_TEST_CODEX").expect("Bazel provides pinned Codex"))
                    .canonicalize()
                    .unwrap();
            let output = boss_command_runner::output_blocking_timeout(
                std::process::Command::new(binary).args(["debug", "models", "--bundled"]),
                std::time::Duration::from_secs(10),
            )
            .unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            validate_catalog(&output.stdout).unwrap();
        }

        #[test]
        fn requires_exact_slug_and_supported_efforts() {
            assert!(validate_catalog(br#"{"models":[{"slug":"gpt-6-astra"}]}"#).is_err());
            assert!(validate_catalog(br#"{"models":[{"slug":"gpt-6.1-sol"}]}"#).is_err());
            let catalog = serde_json::json!({"models":[{"slug":"gpt-6.1-sol", "supported_reasoning_levels":
            (["low", "medium", "high", "xhigh", "max"].map(|effort| serde_json::json!({"effort":effort})))}]});
            validate_catalog(&serde_json::to_vec(&catalog).unwrap()).unwrap();
            assert!(validate_catalog(b"broken").is_err());
        }
    }
}
pub use sol_preflight::{SOL_MODEL, validate_sol_available};

/// Map a Boss effort level onto Codex's reasoning-effort vocabulary.
///
/// Mirrors Claude's five-rung ladder so operator-facing effort names stay
/// consistent across drivers. Codex's sixth rung (`ultra` on `gpt-6-astra` /
/// `gpt-5.6-terra`) is unreachable through [`EffortLevel`] by design.
fn codex_effort_value_for_level(level: EffortLevel) -> Option<&'static str> {
    Some(match level {
        EffortLevel::Trivial => "low",
        EffortLevel::Small => "medium",
        EffortLevel::Medium => "high",
        EffortLevel::Large => "xhigh",
        EffortLevel::Max => "max",
    })
}

/// The Codex base model every automatic selection starts from.
pub const ASTRA_MODEL: &str = "gpt-6-astra";

/// Base model before the engine automatically selects Sol for eligible work:
/// both reasoning modes resolve to `gpt-6-astra`. Terra remains a known
/// catalog SKU (`codex debug models`) but is not selected as a lower
/// tier or fallback.
fn codex_model_for_reasoning(_reasoning: ReasoningMode) -> &'static str {
    ASTRA_MODEL
}

/// One Codex model is selected for all review tiers: Fast, Balanced, and
/// Strong all resolve to `gpt-6-astra`. This table does not infer anything
/// from task effort or reasoning.
fn codex_review_model_for_tier(_tier: ReviewModelTier) -> &'static str {
    ASTRA_MODEL
}

/// Legacy size-derived table. Consulted only for rows with no
/// [`ReasoningMode`]. Keeps untagged rows on the frontier default rather than
/// inventing a size→model progression Codex has not validated.
fn codex_default_model_for_level(_level: EffortLevel) -> &'static str {
    ASTRA_MODEL
}

fn codex_prompt_addendum_for_level(level: EffortLevel) -> Option<&'static str> {
    match level {
        EffortLevel::Trivial | EffortLevel::Small => None,
        EffortLevel::Medium => Some("Sketch a brief plan before you start editing."),
        EffortLevel::Large | EffortLevel::Max => Some(crate::LARGE_EFFORT_PROMPT_ADDENDUM),
    }
}

/// Codex has no Claude-style "auto permissions" model family. Always `false`.
fn codex_model_requires_auto_permissions(_model: &str) -> bool {
    false
}

/// Returns `true` iff `model` names a Codex model — any `gpt-*` slug plus the
/// hidden `codex-auto-review` SKU. Case-insensitive. This is a real
/// predicate: it still rejects Claude/Grok family aliases (`"opus"`,
/// `"sonnet"`, `"claude-opus-4-7"`, `"grok-4.6"`) that must not reach the
/// Codex CLI verbatim. Prefix-matching the whole `gpt-` family is
/// deliberate so a catalog SKU such as `gpt-reserve` or a later
/// generation (`gpt-7-*`) is not silently swapped for `engine_default`.
fn codex_model_belongs_to_driver(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.starts_with("gpt-") || lower == "codex-auto-review"
}

/// Session-scoped tmux config sourced into every codex worker's tmux session
/// at spawn — see `codex-tmux.conf` for why codex needs `mouse on`. Applied
/// via `crate::tmux_session_config_for` / `spawn_flow::start_tmux_worker` in
/// `tools/boss/engine/core`.
pub const CODEX_TMUX_SESSION_CONFIG: &str = include_str!("codex-tmux.conf");

static CODEX_DESCRIPTOR: DriverDescriptor = DriverDescriptor {
    name: "codex",
    harness: crate::HARNESS_CODEX,
    label: "OpenAI Codex",
    binary: "codex",
    config_dir: ".codex",
    agent_rules_filename: "AGENTS.md",
    initial_prompt_filename: "initial-prompt.txt",
    model_menu: ModelMenu {
        resolve_model_effort: None,
        work_type_policy: None,
        // Highest-priority model in `codex debug models` on 0.153.4: frontier
        // agentic coding. 0.159.1 added `gpt-6.1-sol` above it (priority 1
        // on 0.160.1); astra is retained deliberately — swapping the
        // dispatched model is a product decision, not part of a CLI
        // qualification. Step-5 fall-through only — classified rows resolve
        // through `model_for_reasoning`.
        engine_default: ASTRA_MODEL,
        effort_value_for_level: codex_effort_value_for_level,
        default_model_for_level: codex_default_model_for_level,
        model_for_reasoning: codex_model_for_reasoning,
        review_model_for_tier: codex_review_model_for_tier,
        design_investigation_model: Some(|_, _| ASTRA_MODEL),
        investigation_routing: None,
        prompt_addendum_for_level: codex_prompt_addendum_for_level,
        model_requires_auto_permissions: codex_model_requires_auto_permissions,
        model_belongs_to_driver: codex_model_belongs_to_driver,
    },
};

/// Amazon Bedrock (Ergo) via the same Codex CLI harness.
pub const ERGO_MODEL: &str = "global.amazon.ergo-1.0";
/// Env var overriding the Bedrock bearer-token file path (isolated engines and
/// tests). Mirrors `APIKeyStore.bedrockFileOverrideEnvVar` in the macOS app.
pub const BOSS_BEDROCK_TOKEN_FILE_ENV: &str = "BOSS_BEDROCK_TOKEN_FILE";
const BEDROCK_SECRET_STORE_FILENAME: &str = "bedrock-bearer-token";
/// Codex `env_key` / pane export for the Bedrock OpenAI-compatible API.
pub const AWS_BEARER_TOKEN_BEDROCK_ENV: &str = "AWS_BEARER_TOKEN_BEDROCK";
pub const BEDROCK_AWS_REGION: &str = "us-east-2";
pub const BEDROCK_RUNTIME_BASE_URL: &str = "https://bedrock-runtime.us-east-2.amazonaws.com/openai/v1";
pub(crate) const BEDROCK_TOKEN_FILENAME: &str = "bedrock-token";

fn bedrock_effort_value_for_level(level: EffortLevel) -> Option<&'static str> {
    codex_effort_value_for_level(level)
}

fn bedrock_model_for_reasoning(_reasoning: ReasoningMode) -> &'static str {
    ERGO_MODEL
}

fn bedrock_review_model_for_tier(_tier: ReviewModelTier) -> &'static str {
    ERGO_MODEL
}

fn bedrock_default_model_for_level(_level: EffortLevel) -> &'static str {
    ERGO_MODEL
}

fn bedrock_model_belongs_to_driver(model: &str) -> bool {
    model.eq_ignore_ascii_case(ERGO_MODEL)
}

static BEDROCK_DESCRIPTOR: DriverDescriptor = DriverDescriptor {
    name: boss_protocol::DRIVER_SLUG_BEDROCK,
    label: boss_protocol::DRIVER_LABEL_BEDROCK,
    model_menu: ModelMenu {
        resolve_model_effort: None,
        work_type_policy: None,
        engine_default: ERGO_MODEL,
        effort_value_for_level: bedrock_effort_value_for_level,
        default_model_for_level: bedrock_default_model_for_level,
        model_for_reasoning: bedrock_model_for_reasoning,
        review_model_for_tier: bedrock_review_model_for_tier,
        design_investigation_model: Some(|_, _| ERGO_MODEL),
        investigation_routing: None,
        prompt_addendum_for_level: codex_prompt_addendum_for_level,
        model_requires_auto_permissions: codex_model_requires_auto_permissions,
        model_belongs_to_driver: bedrock_model_belongs_to_driver,
    },
    ..CODEX_DESCRIPTOR
};

/// Which model provider a [`CodexDriver`] instance talks to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CodexProvider {
    #[default]
    OpenAi,
    Bedrock,
}

/// Resolve the path to the Bedrock bearer-token file written by the app's
/// `APIKeyStore` file backend (`~/Library/Application Support/Boss/bedrock-bearer-token`),
/// or the explicit override in `BOSS_BEDROCK_TOKEN_FILE` when non-empty.
///
/// Both dev and release macOS builds currently use the 0600 file backend
/// (see `APIKeyStore.swift`). If a future Keychain-backed store is enabled for
/// signed builds, the engine will need a shared Keychain access group with the
/// app to read it directly.
pub fn bedrock_token_store_path() -> Option<PathBuf> {
    if let Ok(override_path) = std::env::var(BOSS_BEDROCK_TOKEN_FILE_ENV)
        && !override_path.is_empty()
    {
        return Some(PathBuf::from(override_path));
    }
    let home = std::env::var_os("HOME").filter(|value| !value.is_empty())?;
    Some(
        PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("Boss")
            .join(BEDROCK_SECRET_STORE_FILENAME),
    )
}

/// Read the Bedrock bearer token fresh from the app's secret-store file.
/// Trims surrounding whitespace and newlines; treats missing, unreadable, or
/// whitespace-only files as absent.
pub fn read_bedrock_bearer_token() -> Option<String> {
    let path = bedrock_token_store_path()?;
    let raw = fs::read_to_string(&path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Credential-recovery probe for `bedrock`: succeeds iff the secret-store file
/// currently yields a non-empty bearer token.
pub fn probe_bedrock_credentials() -> anyhow::Result<()> {
    read_bedrock_bearer_token().map(|_| ()).ok_or_else(|| {
        let path_desc = bedrock_token_store_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| format!("~/Library/Application Support/Boss/{BEDROCK_SECRET_STORE_FILENAME}"));
        anyhow!("Bedrock bearer token is missing or empty at {path_desc}")
    })
}

#[cfg(test)]
pub(crate) static BEDROCK_TOKEN_ENV_TEST_LOCK: Mutex<()> = Mutex::new(());

fn write_bedrock_token_file(codex_home: &Path, token: &str) -> anyhow::Result<PathBuf> {
    let path = codex_home.join(BEDROCK_TOKEN_FILENAME);
    // Remove any existing file or symlink first so a re-provision cannot follow
    // a symlink or inherit looser permissions from a pre-existing file.
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("removing existing Bedrock token file {}", path.display()));
        }
    }
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&path)
        .with_context(|| format!("creating Bedrock token file {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .with_context(|| format!("setting 0600 mode on Bedrock token file {}", path.display()))?;
    }
    file.write_all(token.as_bytes())
        .with_context(|| format!("writing Bedrock token file {}", path.display()))?;
    Ok(path)
}

/// Preamble for the agent-rules file (`AGENTS.md`). Names Codex observability
/// rather than Claude hooks so the shared body below it is not lying about
/// the mechanism this session uses.
///
/// The two Codex-specific tool rules are stated here because they are enforced
/// by a guard that can only refuse, never explain in advance
/// ([`tool_surface_guard`]): both routes are ones Boss's command guardrails
/// cannot observe, so a worker that reaches for them gets a hard block. Saying
/// so up front turns a wasted turn into a known constraint.
///
/// The long-command rule is also Codex-specific, and it exists for one reason:
/// the rollout correlator needs the command's real `exit_code`. `exec_command`'s
/// initial yield is capped at 30 seconds by codex-cli 0.145.0 and has no
/// config/env/CLI override (`--strict-config` rejects the corresponding
/// candidate keys). Unified exec does, however, return a session id and
/// supports empty `write_stdin` polls up to 300 seconds.
///
/// The rule deliberately does **not** require the polls to stay in the
/// originating JavaScript cell. The correlator uses the shell session, not the
/// cell, as its durable unit (`driver/src/codex/rollout_calls.rs` module docs,
/// L21-26): the chunk's `session_id` binds every later polling cell to the
/// originating command (`RolloutCallTracker::observe_output`, covered by
/// `multi_cell_session_is_observed_when_a_later_poll_reports_an_exit_code` in
/// `rollout_calls.rs` and
/// `multi_cell_session_is_not_flagged_after_a_later_poll_reports_its_exit_code`
/// in `progress.rs`). What does need the worker's cooperation is getting a
/// structured `exit_code` onto some chunk of that session: `text(r.output)`
/// discards the `session_id`, so the call stays open, drains as abandoned at
/// the turn boundary (`RolloutCallTracker::drain_open_calls`), surfaces as an
/// `UNOBSERVED_COMMAND_MARKER`, and the engine refuses the run's
/// `no-changes-needed` declaration (`refuse_no_op_declaration` in
/// `core/src/completion/no_op.rs`). The injected example polls in one cell
/// only because that is the simplest loop to write.
///
/// The block says nothing to discourage backgrounding: a job deliberately left
/// running is covered by the engine-wide `propose wait` rule, which the block
/// points at in one sentence.
/// Poll yield the rules ask for when the launch leaves Codex's own
/// `background_terminal_max_timeout` default (300000 ms) in place.
const CODEX_DEFAULT_POLL_YIELD_MS: u64 = 300_000;

const CODEX_AGENT_RULES_PREAMBLE_TEMPLATE: &str = agent_rules_preamble!(
    "via the Codex rollout JSONL file in this run's isolated CODEX_HOME.",
    "\n\
     \n\
     Two tool routes are blocked in this session, because the command\n\
     guardrails cannot see them:\n\
     \n\
     - **Do not use `mcp__*` app tools** (the Codex GitHub/Gmail/Drive\n\
     connectors). Use the shell instead: `gh` for GitHub reads,\n\
     `cube pr create` / `cube pr update` for pull requests, `jj` for VCS.\n\
     - **Do not start interactive, stdin-driven sessions** (a bare `bash` /\n\
     `sh -s` / `python3` REPL, an editor, a pager). Commands typed into those\n\
     sessions are invisible to the guardrails.\n\
     Run each command as its own shell invocation instead:\n\
     `bash -lc '<command>'`, `python3 -c '<code>'`, `python3 <script.py>`,\n\
     `sqlite3 <db> '<sql>'`.\n\
     \n\
     To diagnose any command, use only that invocation's output and logs;\n\
     never infer ownership or blockage from global process-name matches.\n\
     \n\
     For any ordinary command expected to exceed roughly ten seconds, keep its\n\
     session handle and poll it with `write_stdin` until the result carries\n\
     `exit_code`.\n\
     `exec_command` yields after at most 30 seconds; a result containing\n\
     `session_id` means the command is still running — never that it passed or\n\
     failed. `text(r.output)` discards that handle, so use this pattern instead\n\
     (a later cell may keep polling the same `session_id`):\n\
     \n\
     ```js\n\
     let r = await tools.exec_command({cmd: \"bazel test //backend/blob:blob_test //backend/admintasks:admintasks_test\",\n\
     workdir: \"…\", yield_time_ms: 30000, max_output_tokens: 20000});\n\
     while (!(\"exit_code\" in r)) {\n\
       r = await tools.write_stdin({session_id: r.session_id, chars: \"\",\n\
         yield_time_ms: {poll_yield_ms}, max_output_tokens: 20000});\n\
     }\n\
     text(JSON.stringify(r));\n\
     ```\n\
     \n\
     Empty `write_stdin(session_id, chars: \"\")` polling is allowed for a\n\
     session started by an ordinary command; writing commands through stdin\n\
     is not. Do not claim a gate result without the real `exit_code`. Do not\n\
     wrap `bazel build`, `bazel test`, `bazel run`, or `checkleft run` in a\n\
     shell `timeout`; poll those commands until they return a real\n\
     `exit_code`. A build that is still compiling is making progress. If a\n\
     hard cap is ever unavoidable for some other hanging command, it must be\n\
     at least two hours, and a timeout must never be treated as a reason to\n\
     rerun the same command under the same cap. A job you deliberately leave\n\
     running rather than polling it to completion must be declared with\n\
     `\"$BOSS_BIN\" propose wait --reason \"<what you are waiting on>\" --duration <bound>`\n\
     before you end the turn.\n\
     \n\
     Every `boss propose ...` command, including `boss propose pr-created ...`,\n\
     `propose wait`, and terminal `propose done`, MUST run to completion.\n\
     This also applies to any other boss command whose result determines the\n\
     run's outcome, even when you expect it to take less than ten seconds.\n\
     Use `yield_time_ms: 30000`; if it yields a session or cell, keep polling\n\
     until the command exits. Inspect the exit code AND printed result. On\n\
     failure, fix the reported cause and retry; never end the turn with an\n\
     unobserved submission. Accepted terminal declarations may end the run\n\
     before a response arrives; if still running, keep observing the call.\n\
     \n\
     **Do not invent a budget.** Nothing in this session meters your runtime,\n\
     your turns, or your tokens, and you are not the accountant for any of\n\
     them. Never infer a budget from your own context usage or from how long\n\
     the run has taken, and never shorten, narrow, defer, or abandon required\n\
     work — a full suite, a validation gate, a verification step — because it\n\
     \"would take too long\" or because the session feels long. Wait for slow\n\
     commands and poll them to their real `exit_code`. Ending the run with the\n\
     work unfinished is a failed run; a partial result reported as a blocker\n\
     is still a failed run. A blocker is reportable only when something\n\
     external forced it: a command that ran and failed, a missing credential,\n\
     a genuinely conflicting instruction. Say so plainly and show the\n\
     evidence when that happens — and complete the work when it has not."
);

/// Single-pattern gitignore for the workspace-local `.codex/` config dir
/// (prompt + agent-rules copies). Engine-injected files must not appear in
/// `jj status` / `git status`.
const CODEX_DIR_GITIGNORE: &str = "*\n";

/// Env override for the root under which per-run `CODEX_HOME` directories
/// are created. Tests set this so homes land in a disposable temp tree.
pub const CODEX_HOMES_ROOT_ENV: &str = "BOSS_CODEX_HOMES_DIR";

/// Process-global lock for any test that mutates [`CODEX_HOMES_ROOT_ENV`].
/// Hold across the full set/clear of the env var so parallel crate tests
/// (engine_lib_test + driver_test) cannot race the process environment.
///
/// Prefer [`crate::test_support::codex_homes_override`] over taking this
/// lock by hand: it acquires the lock and sets the variable together, so a
/// call site cannot set the variable while forgetting the lock.
pub static CODEX_HOMES_ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Default leaf under the system temp when [`CODEX_HOMES_ROOT_ENV`] is unset.
pub(crate) const CODEX_HOMES_DIR_NAME: &str = "boss-codex-homes";

/// Filename of the hook-trust attestation JSON written next to the run home.
const HOOK_TRUST_ATTESTATION_FILENAME: &str = "hook-trust-attestation.json";

// ---------------------------------------------------------------------------
// Per-run CODEX_HOME path + runtime-state payload
// ---------------------------------------------------------------------------

/// Root directory that holds Boss-owned per-run `CODEX_HOME` trees.
/// Everything under each home is temporary except `sessions/`, which is a
/// link into Boss's durable per-execution transcript store.
///
/// Prefer [`CODEX_HOMES_ROOT_ENV`] when set (tests); otherwise
/// `$TMPDIR/boss-codex-homes`. Never the operator interactive `~/.codex`.
pub fn codex_homes_root() -> PathBuf {
    match std::env::var_os(CODEX_HOMES_ROOT_ENV) {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => std::env::temp_dir().join(CODEX_HOMES_DIR_NAME),
    }
}

/// Sanitize `run_id` to a single path segment under the homes root.
///
/// Refuses empty ids (and ids that sanitize to empty): an empty segment would
/// make [`codex_home_for_run`] resolve to the homes root itself, which teardown
/// must never delete.
pub fn sanitize_run_id_for_home(run_id: &str) -> anyhow::Result<String> {
    crate::home_paths::sanitize_run_id_for_home_labeled(run_id, "CODEX_HOME")
}

/// Absolute path of the Boss-owned per-run `CODEX_HOME` for `run_id`.
///
/// Deterministic so [`CodexDriver::spawn_invocation`] and
/// [`CodexDriver::provision_workspace`] agree without threading the path
/// through [`SpawnRequest`]. Never points at the interactive Codex home.
///
/// # Errors
///
/// Returns an error for empty / unsafe `run_id` values that would resolve to
/// the homes root (see [`sanitize_run_id_for_home`]).
pub fn codex_home_for_run(run_id: &str) -> anyhow::Result<PathBuf> {
    Ok(codex_homes_root_and_home_for_run(run_id)?.1)
}

/// The homes root and the per-run `CODEX_HOME` beneath it, from a *single*
/// read of [`CODEX_HOMES_ROOT_ENV`].
///
/// Callers that need both values must use this rather than pairing their own
/// [`codex_homes_root`] call with [`codex_home_for_run`]: reading the root
/// twice lets a change to the env between the two reads (only tests mutate it,
/// via `test_support::codex_homes_override`) produce a root and a home that
/// disagree, which makes containment checks — here and in
/// [`verified_sessions_root`] — reject a perfectly valid run id.
///
/// # Errors
///
/// Returns an error for empty / unsafe `run_id` values that would resolve to
/// the homes root (see [`sanitize_run_id_for_home`]).
pub fn codex_homes_root_and_home_for_run(run_id: &str) -> anyhow::Result<(PathBuf, PathBuf)> {
    let safe = sanitize_run_id_for_home(run_id)?;
    let root = codex_homes_root();
    let home = root.join(safe);
    // Logical containment: a join of a single segment under an absolute root
    // always starts with that root; keep the check so a future root change
    // cannot silently open an escape.
    if !home.starts_with(&root) || home == root {
        bail!(
            "resolved CODEX_HOME {} is not a strict child of homes root {}",
            home.display(),
            root.display()
        );
    }
    Ok((root, home))
}

/// Sandbox mode for Codex `exec --sandbox` from Boss's abstract worker kind.
///
/// Standard, Triage, and AnswerAgent are gated by the `codex_sandbox_enforced` feature flag
/// (default off): Codex's seatbelt template hardcodes a mach-service
/// allowlist that excludes LaunchServices, so `xcode-locator` fails under
/// `workspace-write` and every bazel build using `apple_support`'s crosstool
/// breaks with it — see `tools/boss/docs/designs/codex-as-a-first-class-agent-driver.md`.
/// With the flag off, they get `danger-full-access`,
/// the same no-OS-sandbox posture the Claude driver has always run workers
/// at (`claude.rs`'s `--permission-mode auto`); the advisory
/// `PATH_GUARD_SCRIPT` PreToolUse hook remains the Boss-data-dir fence
/// either way.
///
/// Reviewer deliberately has no Codex OS sandbox at all. The previous
/// reviewer seatbelt relocated the session's sandbox working root to
/// engine-owned scratch via `--cd` so a single report-body write was
/// permitted while the checkout stayed OS read-only — but that same `--cd`
/// also relocated the hooks `cwd` Boss armed and trust-attested against
/// away from the checkout, desyncing it from the pane's real working
/// directory and making every Codex reviewer appear never-started. Removing
/// the sandbox removes the `--cd` that caused the mismatch: hook `cwd` now
/// falls back to the checkout (see [`CodexDriver::write_permission_config`]),
/// matching the pane's real cwd. Reviewer mutation/publication is instead
/// fenced by [`reviewer_publish_guard`] (Codex has no declarative
/// `permissions.deny` surface to mirror Claude's `reviewer_deny_rules`), and
/// its reviewer prompt and static-analysis
/// PreToolUse guard remain in force. This is the single source of truth for
/// [`CodexDriver::write_permission_config`]'s `extra_args`; the spawn plan
/// emits no `--sandbox` of its own, so these args are the only source of
/// sandbox policy (see [`build_codex_command`]).
pub fn codex_sandbox_for_worker_kind(worker_kind: WorkerKind, sandbox_enforced: bool) -> Option<&'static str> {
    match worker_kind {
        WorkerKind::Reviewer => None,
        // Selected via default_permissions in the rendered config file
        // (render_review_guide_config), not a CLI override — see
        // codex_sandbox_extra_args's doc comment for why.
        WorkerKind::ReviewGuide => None,
        // The progression agent holds no checkout and never writes files, so it
        // gets a read-only profile regardless of the enforcement flag — never
        // the Standard `workspace-write` / `danger-full-access` posture. A bare
        // `--sandbox read-only` would also cut it off from the engine socket and
        // GitHub, which it needs to read the state it diagnoses, so the profile
        // (`render_progression_config`) is selected in the rendered config file
        // like ReviewGuide's.
        WorkerKind::Progression => None,
        WorkerKind::Standard | WorkerKind::Triage | WorkerKind::AnswerAgent => {
            if sandbox_enforced {
                Some("workspace-write")
            } else {
                Some("danger-full-access")
            }
        }
    }
}

/// CLI `extra_args` that encode sandbox policy for the spawn flow.
///
/// `ReviewGuide` deliberately has no `--sandbox`/`--config` override here: its
/// `default_permissions = "review-guide"` profile (extends `:read-only`,
/// adding only the attributed proposal socket) is selected in the rendered
/// config file by [`render_review_guide_config`] instead, because the
/// hook-trust app-server's own `codex app-server` invocation loads only that
/// file and never sees a worker's CLI overrides — a CLI-only override here
/// left the observer unable to see the profile. Keeping selection in exactly
/// one place (the file) means the observer and the real worker spawn can
/// never see different profiles.
pub fn codex_sandbox_extra_args(worker_kind: WorkerKind, sandbox_enforced: bool) -> Vec<String> {
    codex_sandbox_for_worker_kind(worker_kind, sandbox_enforced)
        .map(|sandbox| vec!["--sandbox".into(), sandbox.into()])
        .unwrap_or_default()
}

/// Reclaim a Boss-owned per-run `CODEX_HOME` after retention policy says it
/// is eligible. Refuses anything outside [`codex_homes_root`]. Idempotent
/// when the path is already gone. Used by the engine retention sweep —
/// **not** by interactive `~/.codex` scanning and not by cwd heuristics.
pub fn reclaim_codex_home(codex_home: &Path) -> anyhow::Result<()> {
    assert_codex_home_safe_to_delete(codex_home)?;
    if !codex_home.exists() {
        return Ok(());
    }
    // Re-check after exists: race with another reclaim is fine (NotFound).
    assert_codex_home_safe_to_delete(codex_home)?;
    match fs::remove_dir_all(codex_home) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("removing Boss-owned CODEX_HOME {}", codex_home.display())),
    }
}

/// Refuse to delete a path unless it is a strict, canonicalized child of the
/// Boss-owned homes root. Prevents an empty/malicious `codex_home` in
/// persisted runtime state from wiping the shared root or an unrelated tree.
pub fn assert_codex_home_safe_to_delete(codex_home: &Path) -> anyhow::Result<()> {
    if codex_home.as_os_str().is_empty() {
        bail!("refusing teardown with empty codex_home path");
    }
    let root = codex_homes_root();
    if root.as_os_str().is_empty() {
        bail!("refusing teardown: Boss codex homes root is empty");
    }

    // Canonicalize the root when it exists so macOS `/var` → `/private/var`
    // does not false-negative `starts_with`. If the root has never been
    // created, fall back to the logical path.
    let root_canon = match fs::canonicalize(&root) {
        Ok(p) => p,
        Err(_) => root.clone(),
    };

    if !codex_home.exists() {
        // Nothing to delete; still require logical containment so a bad
        // payload is reported rather than silently no-op'd forever.
        if codex_home == root || codex_home == root_canon {
            bail!(
                "refusing teardown: codex_home {} equals homes root {}",
                codex_home.display(),
                root_canon.display()
            );
        }
        if !(codex_home.starts_with(&root) || codex_home.starts_with(&root_canon)) {
            bail!(
                "refusing teardown: codex_home {} is outside homes root {}",
                codex_home.display(),
                root_canon.display()
            );
        }
        return Ok(());
    }

    let home_canon =
        fs::canonicalize(codex_home).with_context(|| format!("canonicalize CODEX_HOME {}", codex_home.display()))?;
    if home_canon == root_canon {
        bail!(
            "refusing to delete CODEX_HOME {} — equals Boss homes root {}",
            home_canon.display(),
            root_canon.display()
        );
    }
    if !home_canon.starts_with(&root_canon) {
        bail!(
            "refusing to delete CODEX_HOME {} — outside Boss homes root {}",
            home_canon.display(),
            root_canon.display()
        );
    }
    Ok(())
}

/// Opaque payload persisted on the execution as [`DriverRuntimeState`].
///
/// Carries everything teardown needs without scanning a shared provider home:
/// the Boss-owned home path, the auth snapshot identity, and the policy name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexRuntimeState {
    pub codex_home: PathBuf,
    pub auth_source_path: PathBuf,
    pub auth_fingerprint: String,
    pub auth_policy: String,
}

impl CodexRuntimeState {
    pub fn from_snapshot(codex_home: PathBuf, snapshot: &AuthSnapshot) -> Self {
        Self {
            codex_home,
            auth_source_path: snapshot.source_path.clone(),
            auth_fingerprint: snapshot.fingerprint.as_str().to_owned(),
            auth_policy: snapshot.policy.as_str().to_owned(),
        }
    }

    /// Bedrock (and any other no-ChatGPT-auth provider) records empty auth
    /// fields so teardown skips refresh adoption.
    pub fn without_auth(codex_home: PathBuf) -> Self {
        Self {
            codex_home,
            auth_source_path: PathBuf::new(),
            auth_fingerprint: String::new(),
            auth_policy: String::new(),
        }
    }

    pub fn to_driver_runtime_state(&self) -> DriverRuntimeState {
        DriverRuntimeState::new(serde_json::to_value(self).expect("CodexRuntimeState is serializable"))
    }

    pub fn from_driver_runtime_state(state: &DriverRuntimeState) -> anyhow::Result<Self> {
        serde_json::from_value(state.as_value().clone()).context("decoding CodexRuntimeState from DriverRuntimeState")
    }
}

// ---------------------------------------------------------------------------
// Base config.toml (trust + migration suppress; hooks appended later)
// ---------------------------------------------------------------------------

/// Render the non-hook portion of the per-run user `config.toml`.
///
/// - Stamps the workspace as trusted, under every spelling Codex may resolve
///   it to ([`crate::scoped_home::trust_path_variants`]), so the first-run
///   trust dialog never blocks a headless worker.
/// - Suppresses the external-agent (Claude Code) config-migration notice for
///   this home and this project, and pins the underlying memory-import
///   feature off, so a co-located `.claude/` from a prior Claude worker is
///   never imported into this home.
/// - Does **not** write hooks; those are appended by
///   [`write_hooks_and_attest`] after guard scripts are materialised, so the
///   trust gate hashes the exact final handler identity.
///
/// # Key provenance (codex-cli 0.145.0 / `openai/codex`)
///
/// `external_config_migration_prompts` is **not** a top-level field — it is
/// nested under `[notice]` as `notice.external_config_migration_prompts`, a
/// table with `home: Option<bool>` / `home_last_prompted_at` /
/// `projects: BTreeMap<String, bool>` / `project_last_prompted_at`
/// (`codex-rs/config/src/types.rs::ExternalConfigMigrationPrompts`). We set
/// both `home` and this project's entry in `projects` to `true` ("suppress
/// the prompt for this scope").
///
/// That struct only ever gates a **notice** shown by the interactive TUI /
/// app-server client (`codex-rs/tui/src/external_agent_config_migration*.rs`)
/// asking the user whether to import another agent's config — it does not
/// gate the import itself. The actual import path
/// (`codex-rs/app-server/src/external_agent_migration/processor.rs`) only
/// runs in response to an explicit `externalAgentConfig/detect` or `/import`
/// app-server request, which `codex exec` never sends, and is additionally
/// gated by the `external_agent_memory_import` feature flag — confirmed
/// `false` (disabled) by default via `codex features list` on 0.145.0. We
/// pin it `false` explicitly under `[features]` anyway: belt-and-suspenders
/// against a future default flip silently re-enabling import into a
/// Boss-owned home.
///
/// Verified behaviourally (not just "it parses"): a workspace carrying a
/// `.claude/CLAUDE.md` marker does not surface that content anywhere in
/// `codex debug prompt-input`'s model-visible output, with or without these
/// keys set — the import path is structurally unreachable from `codex exec`.
pub fn render_base_config_toml(workspace: &Path) -> String {
    render_base_config_toml_for(workspace, CodexProvider::OpenAi)
}

/// Provider-aware form of [`render_base_config_toml`]. OpenAI is the default
/// used by existing call sites; Bedrock writes the `bedrock-runtime` provider
/// table that hook-trust attests before CLI `-c` overrides exist.
pub fn render_base_config_toml_for(workspace: &Path, provider: CodexProvider) -> String {
    render_config_toml(workspace, render_sandbox_workspace_write_toml(workspace), provider)
}

/// The hooks `cwd` and base `config.toml` [`CodexDriver::write_permission_config`]
/// arms and trust-attests, for `workspace` — identical for every
/// [`WorkerKind`], reviewer included.
///
/// Extracted into its own pure function (rather than left inline in
/// `write_permission_config`'s async body) so this invariant is a one-line
/// diff to break and a hermetic unit test to pin down. The removed reviewer
/// OS sandbox used to special-case this: it relocated Codex's sandbox root
/// (and, with it, the attested hooks `cwd`) to engine scratch via `--cd`,
/// desyncing the attested cwd from the pane's real cwd and making every
/// Codex reviewer appear never-started. A future regression that
/// reintroduces a per-kind `cwd`/config split here would reproduce exactly
/// that bug.
fn codex_hook_context(workspace: &Path, provider: CodexProvider) -> (String, PathBuf) {
    (
        render_base_config_toml_for(workspace, provider),
        workspace.to_path_buf(),
    )
}

/// A read-only filesystem with a single Unix-socket exception. Codex only
/// applies socket allowlists with its network proxy active. With no allowed
/// domains the proxy rejects all IP destinations; Seatbelt also blocks direct
/// IP connections. Never replace this with unrestricted network_access.
#[cfg(test)]
fn render_review_guide_config(workspace: &Path, socket: &Path) -> String {
    render_review_guide_config_for(workspace, socket, CodexProvider::OpenAi)
}

fn render_review_guide_config_for(workspace: &Path, socket: &Path, provider: CodexProvider) -> String {
    render_read_only_socket_profile(workspace, socket, "review-guide", &[], provider)
}

/// The progression agent's profile: the same read-only filesystem and single
/// attributed engine-socket exception as the review guide, plus network access
/// to exactly the GitHub hosts `gh pr view` / `gh pr checks` read from, so the
/// agent can inspect the state it diagnoses. Nothing else is reachable.
const PROGRESSION_ALLOWED_DOMAINS: &[&str] = &["api.github.com", "github.com"];

#[cfg(test)]
fn render_progression_config(workspace: &Path, socket: &Path) -> String {
    render_progression_config_for(workspace, socket, CodexProvider::OpenAi)
}

fn render_progression_config_for(workspace: &Path, socket: &Path, provider: CodexProvider) -> String {
    render_read_only_socket_profile(workspace, socket, "progression", PROGRESSION_ALLOWED_DOMAINS, provider)
}

fn render_read_only_socket_profile(
    workspace: &Path,
    socket: &Path,
    profile: &str,
    allowed_domains: &[&str],
    provider: CodexProvider,
) -> String {
    // Codex 0.153.4 requires a default whenever named permissions exist:
    // https://github.com/openai/codex/blob/rust-v0.153.4/codex-rs/core/src/config/mod.rs#L3404-L3413
    // Unchanged on 0.160.1 ("config defines `[permissions]` profiles but does
    // not set `default_permissions`"):
    // https://github.com/openai/codex/blob/rust-v0.160.1/codex-rs/core/src/config/mod.rs#L3496-L3506
    // The hook-trust app-server loads this file before the worker's CLI
    // overrides exist, so selecting the profile only on the command line
    // makes hooks/list reject the config and return no hooks.
    let domains = format!(
        "{{ {} }}",
        allowed_domains
            .iter()
            .map(|domain| format!("{} = \"allow\"", toml_basic_string(domain)))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let domains = if allowed_domains.is_empty() {
        "{}".to_owned()
    } else {
        domains
    };
    let mut config = format!("default_permissions = \"{profile}\"\nweb_search = \"disabled\"\n");
    config.push_str(&render_config_toml(workspace, String::new(), provider).replace(
        "[features]\n",
        &format!("[features]\nnetwork_proxy = {{ enabled = true, domains = {domains}, allow_upstream_proxy = false, proxy_url = \"http://127.0.0.1:0\", socks_url = \"http://127.0.0.1:0\" }}\n"),
    ));
    config.push_str(&format!(
        "\n[permissions.{profile}]\nextends = \":read-only\"\n[permissions.{profile}.network]\nenabled = true\ndomains = {domains}\nunix_sockets = {{ {} = \"allow\" }}\n",
        toml_basic_string(&socket.display().to_string()),
    ));
    config
}

/// The question Codex's folder-trust dialog asks, as rendered by codex-cli
/// 0.160.1 and 0.169.0 (`Trust this folder? Codex can read, edit, and run
/// files here, …`). The rest of the dialog differs between those releases
/// (`2. Quit` became `2. Back to Agent Command Center`), so only the question
/// is matched.
const CODEX_FOLDER_TRUST_DIALOG_MARKER: &str = "Trust this folder?";

fn render_config_toml(workspace: &Path, sandbox_workspace_write: String, provider: CodexProvider) -> String {
    // Every spelling Codex may look the workspace up under, not only the
    // engine's. Codex keys `[projects]` by the working directory it resolves
    // for itself, which is the physical path, and the two differ whenever the
    // engine's path crosses a symlink. A cube workspace never does, but a
    // progression run works in engine scratch under the system temp directory,
    // and on macOS that is `/var/folders/…`, a symlink to
    // `/private/var/folders/…`. Stamping only the engine's spelling left Codex
    // with no trust entry for the directory it was in, so it opened its
    // "Trust this folder?" dialog instead of the composer and the brief was
    // pasted into the dialog and lost (measured on codex-cli 0.160.1 and
    // 0.169.0; see
    // `docs/investigations/codex-progression-spawn-never-attaches-2026-11-17.md`).
    //
    // TOML basic-string escape for paths that may contain backslashes or quotes.
    let trust_keys: Vec<String> = crate::scoped_home::trust_path_variants(workspace)
        .iter()
        .map(|key| toml_basic_string(key))
        .collect();
    let migration_notice_projects: String = trust_keys.iter().map(|key| format!("{key} = true\n")).collect();
    let trusted_projects: String = trust_keys
        .iter()
        .map(|key| format!("[projects.{key}]\ntrust_level = \"trusted\"\n\n"))
        .collect();
    let bedrock_top_level = match provider {
        CodexProvider::Bedrock => {
            "\n\
             model_provider = \"bedrock-runtime\"\n\
             model_context_window = 1048568\n"
        }
        CodexProvider::OpenAi => "",
    };
    let shell_exclude = match provider {
        CodexProvider::Bedrock => "exclude = [\"AWS_BEARER_TOKEN_BEDROCK\"]\n",
        CodexProvider::OpenAi => "",
    };
    let bedrock_provider_table = match provider {
        CodexProvider::Bedrock => {
            "\n\
             [model_providers.bedrock-runtime]\n\
             name = \"Amazon Bedrock\"\n\
             base_url = \"https://bedrock-runtime.us-east-2.amazonaws.com/openai/v1\"\n\
             env_key = \"AWS_BEARER_TOKEN_BEDROCK\"\n\
             wire_api = \"responses\"\n\
             \n"
        }
        CodexProvider::OpenAi => "",
    };
    let config = format!(
        "# Boss-owned per-run Codex config. Do not hand-edit; regenerated every dispatch.\n\
         \n\
         # Force non-login shells for tool commands and reject explicit\n\
         # login-shell requests. The pane already ran a login shell before\n\
         # exec'ing Codex; a second login at tool-run time is what rebuilds\n\
         # PATH from zprofile and is what the snapshot then freezes. This is a\n\
         # top-level ConfigToml key, not a features-table flag, so it MUST be\n\
         # emitted before the first table header below — a blank line does\n\
         # not close a TOML table, so placing it after the features table\n\
         # would silently make it features.allow_login_shell, which Codex\n\
         # never reads.\n\
         allow_login_shell = false\n\
         {bedrock_top_level}\
         # Suppress the external-agent (Claude Code) config-migration notice\n\
         # for this home and project, and pin the memory-import feature off.\n\
         # Boss workspaces routinely contain a co-located `.claude/` from the\n\
         # Claude driver path; see render_base_config_toml's doc comment for\n\
         # why this is belt-and-suspenders rather than the actual gate.\n\
         [notice.external_config_migration_prompts]\n\
         home = true\n\
         \n\
         [notice.external_config_migration_prompts.projects]\n\
         {migration_notice_projects}\
         \n\
         [features]\n\
         external_agent_memory_import = false\n\
         # Codex snapshots PATH after a login shell re-applies the user's\n\
         # zprofile prepends on top of the already-correct pane PATH, which\n\
         # demotes the worker launcher directory and sends bare `boss`/`cube`\n\
         # through repobin. Naming `$BOSS_BIN` is the invocation contract;\n\
         # pinning snapshot/profile off is the driver-env half of the same\n\
         # hole. Verified to load under --strict-config on 0.145.0, 0.150.0,\n\
         # 0.153.4 and 0.160.1.\n\
         shell_snapshot = false\n\
         \n\
         [shell_environment_policy]\n\
         inherit = \"all\"\n\
         experimental_use_profile = false\n\
         {shell_exclude}\
         {bedrock_provider_table}\
         {sandbox_workspace_write}\
         {trusted_projects}"
    );
    config
}

/// `[sandbox_workspace_write]` table for the per-run `config.toml`.
///
/// Codex's `--sandbox workspace-write` default renders with no
/// `[sandbox_workspace_write]` table at all, so `network_access` and
/// `writable_roots` take Codex's own binary defaults: `false` and `[]`. That
/// denies the localhost TCP bind Bazel's client/server handshake needs
/// (`bazel build` aborts with a `java.net.SocketException`, and Bazel's own
/// shutdown path then hits `sysctl kern.proc.all` outside the seatbelt
/// allowlist, which is what actually surfaces as `FATAL: bazel crashed due to
/// an internal error` — a consequence of the socket failure, not an
/// independent gap) and denies writes to Bazel's cache directories, which sit
/// outside the workspace by default. See "Bazel under the Codex sandbox" in
/// `tools/boss/docs/designs/codex-as-a-first-class-agent-driver.md` for the
/// full repro.
///
/// `network_access = true` grants full outbound network, not a
/// localhost-only tier — Codex's `sandbox_workspace_write` schema is
/// two-valued (`restricted` / `enabled`) with no such tier. Bazel itself also
/// needs real egress here: bzlmod/module-registry fetches and (absent a
/// pinned `.bazelversion`) bazelisk's own version-resolution call both go out
/// over the network on a cold cache.
///
/// This table takes effect under `--sandbox workspace-write`, i.e. for
/// Standard/Triage/AnswerAgent when the `codex_sandbox_enforced` feature flag
/// is on. Reviewer has no Codex OS sandbox, so this table does not apply to
/// reviewer leaves. The default
/// `danger-full-access` path ignores this table (see
/// [`codex_sandbox_for_worker_kind`]).
///
/// `workspace` itself is granted write access by Codex's own cwd default,
/// separate from this function's `writable_roots` list, and does not need a
/// paired `workspace/.git` grant: cube workspaces are non-colocated secondary
/// jj workspaces (`.jj` pointer file, no `.git`) by construction, so there is
/// no colocated `.git` under `workspace` for the sandbox's auto-exclusion to
/// bite. (The retired `codex exec` shape needed `--skip-git-repo-check` to
/// dispatch into a `.git`-less workspace at all; that check — and the flag
/// that bypassed it — is `exec`-specific and does not exist on the bare TUI,
/// which never performs it.) Only the shared store root resolved by
/// [`cube_repo_store_root`] carries a real `.git`.
fn render_sandbox_workspace_write_toml(workspace: &Path) -> String {
    let mut out = String::from(
        "[sandbox_workspace_write]\n\
         network_access = true\n",
    );
    let mut roots = bazel_writable_roots();
    match cube_repo_store_root(workspace) {
        Some(root) => {
            // Codex's workspace-write sandbox name-excludes `.git` from every
            // writable root it renders (verified against codex-cli 0.145.0's
            // seatbelt template: each granted root gets a paired
            // `require-not (subpath ..._EXCLUDED_...)` clause covering its own
            // `.git`). Granting `root` alone lets `jj`/git-backend writes
            // under `.jj` succeed but leaves `root/.git/FETCH_HEAD` and
            // `root/.git/objects/*` denied with `Operation not permitted`,
            // which is exactly where `jj git fetch` and `jj new` write. An
            // explicit `root/.git` entry is its own top-level writable root,
            // so it is not subject to the auto-exclusion applied to `root`.
            let git_dir = root.join(".git");
            roots.push(root);
            roots.push(git_dir);
        }
        None if workspace.join(".jj").join("repo").is_file() => {
            tracing::warn!(
                workspace = %workspace.display(),
                "workspace has a .jj/repo pointer file but it did not resolve to a cube \
                 store root; the sandbox writable-roots grant will omit the shared jj/git \
                 store, which can reproduce 'Operation not permitted' failures on jj/git \
                 commands"
            );
        }
        None => {}
    }
    if !roots.is_empty() {
        let quoted: Vec<String> = roots
            .iter()
            .map(|r| toml_basic_string(&r.display().to_string()))
            .collect();
        out.push_str(&format!("writable_roots = [{}]\n", quoted.join(", ")));
    }
    out.push('\n');
    out
}

/// Resolve the writable roots Bazel needs outside the workspace.
///
/// Always includes Bazel's default `output_user_root` (the parent of the
/// per-workspace `output_base` holding the local Bazel server's state, action
/// cache, and sandboxed execroots) — mirroring Bazel's own client resolution
/// order rather than hardcoding a path: `TEST_TMPDIR` first (Bazel's
/// convention for a bazel-in-bazel test invocation providing its own scratch
/// root — the same convention Boss's own bazel-gated test suite for this
/// function relies on), then the platform cache-dir default Bazel falls back
/// to when no `--output_user_root` flag applies.
///
/// On macOS that default alone (`~/Library/Caches/bazel`) is not enough:
/// live verification against this repo showed non-fatal but noisy
/// `Operation not permitted` disk-cache write failures, because mono's own
/// root `.bazelrc` points `--disk_cache` at `~/.cache/bazelcache` — an
/// XDG-style path outside `~/Library/Caches` even on macOS. That convention
/// (shared dotfiles across Linux/macOS hosts pointing bazel cache flags at
/// `~/.cache`) is common enough that granting it isn't a one-repo special
/// case, so macOS additionally grants `~/.cache` outright, covering wherever
/// a repo's `.bazelrc` points `--disk_cache` / `--repository_cache` under it.
/// Non-macOS already resolves under `${XDG_CACHE_HOME:-~/.cache}` natively,
/// so no second root is needed there.
///
/// Returns an empty `Vec` when `HOME` is unset/empty, leaving `writable_roots`
/// unset so Codex falls back to its own `[]` default rather than a guessed
/// path.
fn bazel_writable_roots() -> Vec<PathBuf> {
    bazel_writable_roots_impl(
        std::env::var("TEST_TMPDIR").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
        std::env::var("XDG_CACHE_HOME").ok().as_deref(),
    )
}

/// Env-injected core of [`bazel_writable_roots`], so tests can exercise every
/// resolution branch without mutating process-global env (`HOME` in
/// particular is read by far too much shared test-process state — tempfile,
/// other threads' tests — to remove safely, even under the crate's
/// `ENV_LOCK` convention for its own Boss-owned env vars).
fn bazel_writable_roots_impl(
    test_tmpdir: Option<&str>,
    home: Option<&str>,
    xdg_cache_home: Option<&str>,
) -> Vec<PathBuf> {
    let mut roots: Vec<_> = bazel_support::cache_root(test_tmpdir, home, xdg_cache_home, cfg!(target_os = "macos"))
        .into_iter()
        .collect();
    if cfg!(target_os = "macos")
        && test_tmpdir.filter(|v| !v.is_empty()).is_none()
        && let Some(home) = home.filter(|v| !v.is_empty())
    {
        roots.push(PathBuf::from(home).join(".cache"));
    }
    roots
}

/// Resolve the shared cube jj store root for `workspace`, if it is a cube
/// secondary jj workspace.
///
/// Every cube-leased workspace's `.jj/repo` is not a directory but jj's own
/// *pointer file* for a secondary workspace: its entire contents are the
/// path (jj writes it absolute) to the shared store, e.g.
/// `~/.local/share/cube/repos/<repo>/.jj/repo`. The pointer is written by
/// `jj workspace add` when cube attaches the workspace to the canonical
/// store, so the path is read from cube's actual layout rather than
/// assembled from a fixed prefix.
///
/// `jj commit`/`describe`/`bookmark create`/`git fetch` all write into this
/// shared store (table-store locks, refs, `FETCH_HEAD`) even though the
/// command runs from the leased workspace directory, which is a different
/// path entirely — see "Bazel under the Codex sandbox" in
/// `tools/boss/docs/designs/codex-as-a-first-class-agent-driver.md`. This
/// returns the checkout root that owns the store (`<repos>/<repo>`, i.e.
/// `.jj`'s parent), not just `.jj/repo` itself, because a colocated `.git/`
/// sits alongside `.jj/` at that same level and needs the same write access
/// (e.g. `.git/FETCH_HEAD` on `jj git fetch`).
///
/// Returns `None` when `workspace` is not a cube secondary jj workspace: no
/// `.jj/repo` pointer file, or its contents don't have the expected
/// `.jj/repo` shape (plain/colocated dev checkouts, most test fixtures).
fn cube_repo_store_root(workspace: &Path) -> Option<PathBuf> {
    let jj_dir = workspace.join(".jj");
    let pointer = fs::read_to_string(jj_dir.join("repo")).ok()?;
    let pointer_path = PathBuf::from(pointer.trim());
    // jj resolves a relative `.jj/repo` pointer relative to the workspace's
    // own `.jj` directory, not the workspace root — mirror that here so a
    // relative pointer still yields an absolute, sandbox-usable root.
    let store_repo_dir = if pointer_path.is_absolute() {
        pointer_path
    } else {
        jj_dir.join(pointer_path)
    };
    if store_repo_dir.file_name()?.to_str()? != "repo" {
        return None;
    }
    let store_jj_dir = store_repo_dir.parent()?;
    if store_jj_dir.file_name()?.to_str()? != ".jj" {
        return None;
    }
    Some(normalize_lexically(store_jj_dir.parent()?))
}

/// Lexically collapse `.`/`..` components without touching the filesystem
/// (no symlink resolution, unlike [`Path::canonicalize`]), so a writable
/// root derived from a relative `.jj/repo` pointer comes out as a clean
/// absolute path rather than one still carrying `..` segments.
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

fn toml_basic_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// ---------------------------------------------------------------------------
// Spawn command (pane-safe)
// ---------------------------------------------------------------------------

/// Build the bare `codex …` command body — the interactive TUI, no
/// subcommand. Retired `codex exec` for the one-shape decision recorded in
/// `docs/investigations/codex-tui-pivot-pricing-2026-07-30.md`: two of the
/// three flags the old `exec` contract required are hard argument errors on
/// this shape, and the flag this shape needs is a hard argument error on
/// `exec` — "support both" is a spawn-line contract conflict, not a
/// configuration choice.
///
/// Contract (also enforced by `assert_codex_spawn_contract` in core):
/// - requires `--strict-config`, `--no-alt-screen`, and `-a never`
///   (`--no-alt-screen` disables the alternate screen so the viewport and a
///   full-screen read diverge and scrollback accumulates across turns,
///   instead of being capped at one screenful under the default alt-screen
///   mode — measured in the pivot spike (V2); `-a never` pins the approval
///   policy so a long-lived session never blocks on a human approval
///   prompt Boss cannot answer — Boss's own `--sandbox` policy is the real
///   authorization boundary)
/// - forbids `--color`, `--skip-git-repo-check`, and `--json` — each is a
///   hard argument error on the bare TUI (measured against `codex-cli
///   0.145.0` in the pivot spike): `--color`/`--skip-git-repo-check` were
///   required on the retired `exec` shape, and `--json` never existed on
///   either shape as anything but a hard error here.
///
/// No `< /dev/null` stdin redirect: that existed so `codex exec` would not
/// block reading stdin, and a TUI needs the tty to read typed input,
/// including the pane's own initial-prompt line.
///
/// No `--no-daemon` either, and none is needed. codex-cli 0.156 introduced a
/// shared background app-server daemon and 0.157 made interactive sessions
/// attach to (and auto-start) it by default; a per-run `CODEX_HOME` that
/// silently spawned a daemon outliving the pane would break teardown, home
/// retention and the rollout contract. Measured on 0.160.1 (2026-10-06):
/// `--strict-config` alone forces embedded mode — the TUI reports
/// `Running without the shared background server: --strict-config requires
/// embedded mode.` and no `codex app-server` process appears for the run's
/// home — so the flag this contract already requires is the guarantee.
/// `--no-daemon` would add nothing on 0.160.1 and is a hard argument error on
/// 0.153.4, which production hosts may still be running.
pub fn build_codex_command(request: &SpawnRequest<'_>) -> String {
    build_codex_command_with_options(request, &LaunchOptions::default())
}

/// [`build_codex_command`] with the launch knobs the runner resolved from
/// the arm set. With [`LaunchOptions::default`] the line is byte-identical
/// to [`build_codex_command`]; a set
/// [`LaunchOptions::codex_background_terminal_timeout_ms`] appends one
/// per-launch `-c background_terminal_max_timeout=<ms>` override, which
/// `--strict-config` accepts on the pinned Codex.
pub fn build_codex_command_with_options(request: &SpawnRequest<'_>, options: &LaunchOptions) -> String {
    let SpawnRequest {
        model,
        effort,
        // Codex does not take a Claude `--settings` file; settings live in
        // CODEX_HOME/config.toml. The path is ignored here.
        settings_path: _,
        // Claude-only model-family concept; inert for Codex.
        non_opus_auto_mode: _,
        permission_mode_override: _,
        run_id: _,
    } = request;

    // Sandbox policy is fully supplied by PermissionArtifacts::extra_args.
    // In particular, reviewers intentionally receive no `--sandbox` flag: the
    // sandbox required a `--cd` into engine scratch to permit its one report
    // write, and that `--cd` desynced the hooks `cwd` Boss trust-attests from
    // the pane's real cwd, which is what made every Codex reviewer appear
    // never-started (see `codex_sandbox_for_worker_kind`'s doc comment). Do
    // not add a default here, or an empty reviewer policy could silently
    // retain one.
    let mut cmd = String::from("codex --strict-config --no-alt-screen -a never");
    cmd.push_str(" -m ");
    // Model / effort tokens come from operator config and work-item metadata;
    // shell-quote so a future slug with spaces/metacharacters cannot break
    // the pane command line.
    cmd.push_str(&shell_quote(model));
    if let Some(e) = effort {
        // Per-model effort: `-c model_reasoning_effort=<level>`.
        cmd.push_str(" -c model_reasoning_effort=");
        cmd.push_str(&shell_quote(e));
    }
    if let Some(timeout_ms) = options.codex_background_terminal_timeout_ms {
        cmd.push_str(&format!(" -c background_terminal_max_timeout={timeout_ms}"));
    }
    cmd.push('\n');
    super::initial_prompt::launcher_command(CODEX_DESCRIPTOR.config_dir, &cmd)
}

// ---------------------------------------------------------------------------
// Hook wiring into CODEX_HOME (deny-only PreToolUse + trust attest)
// ---------------------------------------------------------------------------

/// One materialised PreToolUse guard as an absolute executable path.
///
/// The trust gate requires a real filesystem path (not an inline
/// `python3 -c` string): `arm_and_attest` content-binds and path-checks the
/// command. Wrappers live under `$CODEX_HOME/guards/`.
///
/// `pub` (fields included) so the config-schema conformance check in
/// `engine/core`'s `version_pin` can build the exact `append_hooks_toml`
/// input production uses, without re-implementing guard materialisation.
#[derive(Debug, Clone)]
pub struct MaterializedGuard {
    /// Absolute path written into `config.toml` `command = "…"`.
    pub command_path: PathBuf,
    /// Matcher for PreToolUse (`".*"` covers all tools; Bash-only where the
    /// Claude path used a Bash matcher).
    pub matcher: Option<&'static str>,
    /// Codex command-hook timeout in seconds. `None` uses Codex's 600s default.
    /// The checkleft push guard sets this above its own 7200s subprocess
    /// budget so the inner fail-open wins rather than Codex cutting the gate
    /// short at 600s.
    pub timeout_sec: Option<u64>,
}

/// Deny-by-default `PreToolUse` guard for the Codex progression agent.
///
/// Codex has no declarative `permissions.deny`, and the progression profile
/// opens `github.com` / `api.github.com` (so `gh pr view` works) — a network
/// allowlist cannot tell a GitHub read from an authenticated write. This guard
/// is the command-level layer: it admits only the progression inspection and
/// declaration surface (the same set as `progression_allow_rules`) plus a few
/// read-only file commands, and rejects everything else, including mutating
/// `gh`, `jj`, `git`, `cube`, redirections, substitutions and chaining.
fn codex_progression_guard_script() -> String {
    guard_python::with_command_tokenizer(PROGRESSION_SCRIPT_TEMPLATE)
}

const PROGRESSION_SCRIPT_TEMPLATE: &str = r#"#!/usr/bin/env python3
import json
import os
import re
import shlex
import sys

# COMMAND_TOKENIZER_FRAGMENT

BOSS_BINS = ('boss', '$BOSS_BIN', '${BOSS_BIN}')
BOSS_VERBS = (('propose',), ('task', 'show'), ('task', 'list'), ('pr', 'status'))
GH_VERBS = (('pr', 'view'), ('pr', 'checks'))
READ_COMMANDS = ('cat', 'ls', 'head', 'tail', 'nl', 'wc', 'rg')
SECRET_MARKERS = ('.codex', '.ssh', '.aws', '.gnupg', 'auth.json')
# Characters the shell expands or reinterprets. shlex does no expansion, so a
# token it returns is not the argument the shell will pass; admit only text with
# none of these outside single quotes (after the leading `$BOSS_BIN`).
UNSAFE_CHARS = ('$', '<', '>', '{', '}', '~', '!', '*', '?', '[', ']', '\n', '\r', '\x00')
RG_SAFE_FLAGS = frozenset((
    '-n', '-i', '-S', '-s', '-l', '-c', '-w', '-F', '-v', '-H', '-N', '-o', '-q',
    '-e', '-g', '-t', '-T', '-m', '-A', '-B', '-C', '-U', '--',
    '--files', '--line-number', '--ignore-case', '--smart-case', '--case-sensitive',
    '--files-with-matches', '--count', '--word-regexp', '--fixed-strings',
    '--invert-match', '--with-filename', '--no-line-number', '--only-matching',
    '--quiet', '--glob', '--type', '--max-count', '--after-context',
    '--before-context', '--context', '--no-heading', '--heading',
))

def literal_only(command, head):
    rest = command.lstrip()
    if head.startswith('$'):
        for form in ('"' + head + '"', head):
            if rest.startswith(form):
                rest = rest[len(form):]
                break
    quote = None
    escaped = False
    for ch in rest:
        if ch in ('\n', '\r', '\x00'):
            return False
        if quote == "'":
            if ch == "'":
                quote = None
            continue
        if ch in UNSAFE_CHARS:
            return False
        if escaped:
            escaped = False
        elif ch == '\\':
            escaped = True
        elif ch == quote:
            quote = None
        elif quote is None and ch in ("'", '"'):
            quote = ch
    return quote is None and not escaped

def rg_safe(rest):
    options_done = False
    for t in rest:
        if options_done or not t.startswith('-') or t == '-':
            continue
        if t == '--':
            options_done = True
            continue
        if t.split('=', 1)[0] not in RG_SAFE_FLAGS:
            return False
    return True

def starts_with(tokens, verbs):
    return any(tuple(tokens[:len(verb)]) == verb for verb in verbs)

def allowed_bash(command):
    if not isinstance(command, str):
        return False
    if any(marker in command for marker in ('`', '$(', '<(', '>(')):
        return False
    groups = command_groups(command)
    if len(groups) != 1:
        return False
    tokens = list(groups[0])
    if not tokens or any(re.match(r'^[0-9]*[<>]', token) for token in tokens):
        return False
    head, rest = tokens[0], tokens[1:]
    if not literal_only(command, head):
        return False
    if head in BOSS_BINS:
        return starts_with(rest, BOSS_VERBS)
    if head == 'gh':
        return starts_with(rest, GH_VERBS)
    if head in READ_COMMANDS:
        if head == 'rg' and not rg_safe(rest):
            return False
        return not any(marker in token for token in rest for marker in SECRET_MARKERS)
    return False

def allowed(payload):
    if not isinstance(payload, dict):
        return False
    tool = payload.get('tool_name')
    if tool in ('Read', 'Grep', 'Glob'):
        return True
    if tool != 'Bash':
        return False
    tool_input = payload.get('tool_input')
    return isinstance(tool_input, dict) and allowed_bash(tool_input.get('command'))

try:
    payload = json.load(sys.stdin)
    approved = allowed(payload)
except Exception:
    payload = None
    approved = False
if approved:
    print(json.dumps({"decision": "approve"}))
else:
    tool = payload.get("tool_name", "(unreadable payload)") if isinstance(payload, dict) else "(unreadable payload)"
    print(json.dumps({"decision": "block", "reason": "Blocked: the progression agent may only inspect state (boss task show/list, boss pr status, gh pr view/checks, read-only file commands) and declare through boss propose; edits, writes, jj/git/cube and mutating gh are forbidden (matched tool: " + str(tool) + ")."}))
"#;

/// Materialise Boss guard scripts under `codex_home/guards/` and return the
/// absolute paths Codex will invoke.
#[cfg(test)]
fn materialize_guards(codex_home: &Path, config: &ToolUseInterceptionConfig) -> anyhow::Result<Vec<MaterializedGuard>> {
    materialize_guards_for(codex_home, config, false)
}

/// [`materialize_guards`] with the worker-kind posture the interception config
/// does not carry: `progression` arms the deny-by-default progression guard.
fn materialize_guards_for(
    codex_home: &Path,
    config: &ToolUseInterceptionConfig,
    progression: bool,
) -> anyhow::Result<Vec<MaterializedGuard>> {
    let guards_dir = codex_home.join("guards");
    fs::create_dir_all(&guards_dir).with_context(|| format!("creating {}", guards_dir.display()))?;

    // Every guard below is invoked through this shim rather than directly, so
    // each decision lands in the run's guard trace and a guard that cannot
    // answer becomes a block instead of Codex's silent approval. See
    // [`guard_trace`].
    let shim = guards_dir.join(GUARD_TRACE_SHIM_FILENAME);
    write_executable(&shim, GUARD_TRACE_SHIM_SCRIPT)?;
    // The shim is the one file in the chain the attestation cannot bind (it
    // hashes each wrapper, the `command` path). Each wrapper — which *is*
    // bound — re-checks this digest before exec'ing the shim, so replacing the
    // shim can no longer neutralise every guard with the hashes still valid.
    let shim_sha256 = sha256_hex_prefixed(GUARD_TRACE_SHIM_SCRIPT.as_bytes());
    let trace_path = guard_trace_path(codex_home);

    let mut out = Vec::new();

    /// One guard to materialise: the Python that decides, plus how it is armed.
    struct Planned {
        name: &'static str,
        source: GuardSource,
        matcher: &'static str,
        extra_env: Vec<(&'static str, String)>,
    }
    /// Where a guard's executable comes from.
    enum GuardSource {
        /// Inline Python that must be written into `CODEX_HOME` first.
        Inline(String),
        /// A script the engine already wrote outside `CODEX_HOME` (the shared
        /// path / checkleft gates, which are not Codex-specific).
        Existing(PathBuf),
    }

    let mut planned: Vec<Planned> = Vec::new();

    // 1. Path guard — local workers only (script never ships to remotes).
    //    `.*` because it must also see Codex's `apply_patch` file edits, whose
    //    target paths live in the patch body rather than a `file_path` key.
    if let (Some(data_dir), Some(guard_script)) = (&config.data_dir, &config.path_guard_script) {
        planned.push(Planned {
            name: "path_guard",
            source: GuardSource::Existing(guard_script.clone()),
            matcher: ".*",
            extra_env: vec![("BOSS_DATA_DIR", data_dir.display().to_string())],
        });
    }

    // 1b. Shared-source-store write gate — local workers of every kind. The
    //     engine materialises the script outside CODEX_HOME (it is not
    //     Codex-specific); the wrapper hands it the workspace so it can derive
    //     cube's repos root. `Bash` only: it judges shell commands.
    if let Some(guard_script) = &config.git_store_guard_script {
        let mut extra_env = Vec::new();
        if let Some(workspace) = &config.workspace_path {
            extra_env.push((
                crate::git_store_guard::GIT_STORE_GUARD_WORKSPACE_ENV,
                workspace.display().to_string(),
            ));
        }
        planned.push(Planned {
            name: "git_store_guard",
            source: GuardSource::Existing(guard_script.clone()),
            matcher: "Bash",
            extra_env,
        });
    }

    // 2. Boss-launch guard — always on. Materialise the Claude inline
    //    `python3 -c` body as a real .py so the trust gate can path-check it.
    planned.push(Planned {
        name: "boss_launch_guard",
        source: GuardSource::Inline(python_c_to_script(BOSS_LAUNCH_GUARD_COMMAND)?),
        matcher: "Bash",
        extra_env: Vec::new(),
    });

    // 2b. GitHub repository settings & administration write guard — armed for
    //     all workers; controlled at runtime by `github_repo_admin_guard` via
    //     `BOSS_FEATURE_FLAGS_PATH`.
    planned.push(Planned {
        name: "github_repo_admin_guard",
        source: GuardSource::Inline(crate::github_repo_admin_guard::script().to_owned()),
        matcher: "Bash",
        extra_env: crate::github_repo_admin_guard::codex_extra_env(config.data_dir.as_deref()),
    });

    // 3. Codex tool-surface guard — always on, and `.*` by necessity: it is
    //    the only guard that sees non-`Bash` tool names. Closes the two routes
    //    a command matcher structurally cannot reach — `mcp__*` app tools, and
    //    interactive sessions that `write_stdin` would drive with no hook of
    //    its own. See [`tool_surface_guard`].
    planned.push(Planned {
        name: "codex_tool_surface_guard",
        source: GuardSource::Inline(codex_tool_surface_guard_script()),
        matcher: ".*",
        extra_env: Vec::new(),
    });

    // 4. PR redirect — Standard workers only.
    if config.is_standard_worker {
        let extra_env = if config.is_revision {
            vec![(PR_REDIRECT_REVISION_ENV, "1".to_owned())]
        } else {
            Vec::new()
        };
        planned.push(Planned {
            name: "pr_redirect_guard",
            source: GuardSource::Inline(python_c_to_script(PR_REDIRECT_GUARD_COMMAND)?),
            matcher: "Bash",
            extra_env,
        });
    }

    // 5. Checkleft push guard — local Standard workers only.
    if config.is_standard_worker
        && let Some(checkleft_script) = &config.checkleft_guard_script
    {
        planned.push(Planned {
            name: "checkleft_push_guard",
            source: GuardSource::Existing(checkleft_script.clone()),
            matcher: "Bash",
            // Covers the guard script's sequential probe + run budgets so a
            // contended Bazel compile is not fail-closed by the shim
            // (default 420s) or Codex's 600s command-hook default.
            extra_env: vec![(
                "BOSS_GUARD_TIMEOUT_SECONDS",
                crate::CHECKLEFT_GUARD_HOOK_TIMEOUT_SECS.to_string(),
            )],
        });
    }

    // 5. Reviewer static-analysis guard blocks build/test/format/generate
    // and executable-code commands. Codex reviewers intentionally have no
    // OS sandbox (see `codex_sandbox_for_worker_kind`'s doc comment).
    if config.is_reviewer {
        planned.push(Planned {
            name: "reviewer_static_analysis_guard",
            source: GuardSource::Inline(python_c_to_script(REVIEWER_STATIC_ANALYSIS_GUARD_COMMAND)?),
            matcher: "Bash",
            extra_env: Vec::new(),
        });
        // Codex-specific replacement for Claude/Grok's declarative
        // `reviewer_deny_rules`: no OS sandbox and no `permissions.deny`
        // equivalent means nothing else stops a Codex reviewer from editing
        // the checkout or publishing. `.*` because it must see `apply_patch`
        // (not just `Bash`). See `reviewer_publish_guard`.
        planned.push(Planned {
            name: "reviewer_publish_guard",
            source: GuardSource::Inline(codex_reviewer_publish_guard_script()),
            matcher: ".*",
            extra_env: Vec::new(),
        });
    }

    // Review guides may only submit their result through the proposal command.
    if config.is_review_guide {
        planned.push(Planned {
            name: "review_guide_guard",
            source: GuardSource::Inline(codex_review_guide_guard_script()),
            matcher: ".*",
            extra_env: Vec::new(),
        });
    }

    // The progression agent holds no checkout and may only inspect and declare.
    // Its profile opens GitHub hosts, which a network allowlist alone cannot
    // split into reads and writes, so every tool call goes through this guard.
    if progression {
        planned.push(Planned {
            name: "progression_guard",
            source: GuardSource::Inline(codex_progression_guard_script()),
            matcher: ".*",
            extra_env: Vec::new(),
        });
    }

    // 7. Revision PR guard.
    if config.is_revision {
        planned.push(Planned {
            name: "revision_pr_guard",
            source: GuardSource::Inline(python_c_to_script(REVISION_PR_GUARD_COMMAND)?),
            matcher: "Bash",
            extra_env: Vec::new(),
        });
    }

    for (index, guard) in planned.into_iter().enumerate() {
        let guard_name = format!("{index:02}_{}", guard.name);
        let guard_path = match guard.source {
            GuardSource::Inline(source) => {
                let script = guards_dir.join(format!("{guard_name}.py"));
                write_executable(&script, &source)?;
                script
            }
            GuardSource::Existing(path) => path,
        };
        // Content-bind the guard the shim will run. The trust gate hashes the
        // wrapper (the `command` path); this is what keeps the guard itself
        // bound, and the shim re-checks it on every invocation.
        let guard_sha256 = sha256_hex_prefixed(
            &fs::read(&guard_path).with_context(|| format!("reading guard {}", guard_path.display()))?,
        );
        let wrapper = guards_dir.join(format!("{guard_name}.sh"));
        write_executable(
            &wrapper,
            &wrapper_body(
                &shim,
                &shim_sha256,
                &guard_path,
                &guard_name,
                &guard_sha256,
                &trace_path,
                &guard.extra_env,
            ),
        )?;
        out.push(MaterializedGuard {
            command_path: fs::canonicalize(&wrapper).unwrap_or(wrapper),
            matcher: Some(guard.matcher),
            timeout_sec: (guard.name == "checkleft_push_guard")
                .then_some(crate::CHECKLEFT_GUARD_CODEX_RUNNER_TIMEOUT_SECS),
        });
    }

    if out.is_empty() {
        bail!("CodexDriver refuses to arm zero PreToolUse guards (ToolUseInterception declared)");
    }
    Ok(out)
}

/// Extract the Python source from a Claude-style `python3 -c "…"` command
/// constant so it can live as a real `.py` file under CODEX_HOME.
fn python_c_to_script(command: &str) -> anyhow::Result<String> {
    // Constants are `python3 -c "\n…\n"` (possibly multi-line). Find the
    // opening quote after `-c` and take the rest minus the trailing quote.
    let Some(c_pos) = command.find("-c") else {
        bail!(
            "guard command is not python3 -c form: {}",
            &command[..command.len().min(40)]
        );
    };
    let after_c = command[c_pos + 2..].trim_start();
    let body = after_c
        .strip_prefix('"')
        .or_else(|| after_c.strip_prefix('\''))
        .ok_or_else(|| anyhow!("guard -c payload is not quoted"))?;
    let body = body
        .strip_suffix('"')
        .or_else(|| body.strip_suffix('\''))
        .unwrap_or(body);
    // Ensure the file is a proper script (shebang optional — we invoke via path).
    Ok(format!("#!/usr/bin/env python3\n{body}\n"))
}

fn write_executable(path: &Path, body: &str) -> anyhow::Result<()> {
    fs::write(path, body).with_context(|| format!("writing {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).with_context(|| format!("chmod +x {}", path.display()))?;
    }
    Ok(())
}

/// Append `[[hooks.PreToolUse]]` entries for the materialised guards.
///
/// `pub`: the config-schema conformance check in `engine/core` calls this
/// directly (with a synthetic guard list) so it validates the exact same
/// hooks-appended document production writes, not a hand-rolled stand-in.
pub fn append_hooks_toml(base: &str, guards: &[MaterializedGuard]) -> String {
    let mut out = base.to_owned();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("# Boss deny-only PreToolUse guardrails (ToolUseInterception).\n");
    for guard in guards {
        out.push_str("[[hooks.PreToolUse]]\n");
        if let Some(matcher) = guard.matcher {
            out.push_str(&format!("matcher = \"{matcher}\"\n"));
        }
        out.push_str("[[hooks.PreToolUse.hooks]]\n");
        out.push_str("type = \"command\"\n");
        if let Some(timeout) = guard.timeout_sec {
            out.push_str(&format!("timeout = {timeout}\n"));
        }
        out.push_str(&format!(
            "command = {}\n\n",
            toml_basic_string(&guard.command_path.display().to_string())
        ));
    }
    out
}

/// Write hook definitions into `codex_home/config.toml`, stamp trust, and
/// live-attest via `codex app-server` `hooks/list`. Refuses on silence.
///
/// Hooks are regenerated every call so the attested identity matches the
/// exact handlers Boss is about to arm. Guard scripts are materialised as
/// real executables under `$CODEX_HOME/guards/` (the trust gate path-checks
/// them; inline `python3 -c` is not accepted).
pub fn write_hooks_and_attest(
    codex_home: &Path,
    hook_cwd: &Path,
    base_config: &str,
    config: &ToolUseInterceptionConfig,
    progression: bool,
    codex_bin: &Path,
    observe_timeout: Option<Duration>,
) -> anyhow::Result<()> {
    fs::create_dir_all(codex_home).with_context(|| format!("creating CODEX_HOME {}", codex_home.display()))?;

    let guards = materialize_guards_for(codex_home, config, progression)?;
    let full = append_hooks_toml(base_config, &guards);
    let config_path = codex_home.join("config.toml");
    fs::write(&config_path, full).with_context(|| format!("writing {}", config_path.display()))?;

    // Prefer realpath form for ArmRequest so state keys match Codex on macOS
    // (`/private/var/...`).
    let config_path_abs = fs::canonicalize(&config_path).unwrap_or(config_path.clone());
    let codex_home_abs = fs::canonicalize(codex_home).unwrap_or(codex_home.to_path_buf());
    let cwd_abs = fs::canonicalize(hook_cwd).unwrap_or(hook_cwd.to_path_buf());

    let hook_specs: Vec<CommandHookSpec> = guards
        .iter()
        .enumerate()
        .map(|(group_index, guard)| {
            CommandHookSpec::builder()
                .event(HookEvent::PreToolUse)
                .maybe_matcher(guard.matcher.map(str::to_owned))
                .command(guard.command_path.clone())
                .maybe_timeout_sec(guard.timeout_sec)
                .group_index(group_index)
                .handler_index(0usize)
                .require_guard_executable(true)
                .build()
        })
        .collect();

    let request = ArmRequest::builder()
        .codex_home(codex_home_abs)
        .config_path(config_path_abs)
        .cwd(cwd_abs)
        .hooks(hook_specs)
        .codex_bin(codex_bin.to_path_buf())
        .maybe_observe_timeout(observe_timeout)
        .build();

    let attestation = arm_and_attest(&request)
        .map_err(|err| anyhow!("Codex hook-trust gate refused to arm PreToolUse guards: {err}"))?;

    // One derivation, shared with the per-turn re-check that reads it back: a
    // writer and reader that each build this path would drift into reporting
    // every turn boundary as a broken chain.
    let attestation_path = guard_chain::attestation_path(codex_home);
    write_attestation_file(&attestation_path, &attestation)
        .map_err(|err| anyhow!("writing hook-trust attestation: {err}"))?;

    tracing::info!(
        codex_home = %codex_home.display(),
        guards = guards.len(),
        "codex: armed and attested PreToolUse guardrails"
    );
    Ok(())
}

/// Resolve the `codex` binary used for live hook-trust observation.
#[cfg(not(test))]
fn resolve_codex_bin() -> PathBuf {
    which_codex().unwrap_or_else(|| PathBuf::from("codex"))
}

// Unit tests must use the Bazel-declared release, never an ambient installation.
#[cfg(test)]
fn resolve_codex_bin() -> PathBuf {
    PathBuf::from(std::env::var_os("BOSS_TEST_CODEX").expect("Bazel must provide pinned Codex"))
        .canonicalize()
        .expect("Bazel pinned Codex binary must exist")
}

#[cfg(not(test))]
fn which_codex() -> Option<PathBuf> {
    let output = Command::new("which").arg("codex").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

// ---------------------------------------------------------------------------
// CodexDriver
// ---------------------------------------------------------------------------

/// OpenAI Codex CLI driver.
///
/// Registered under the `"codex"` slug (OpenAI) and `"bedrock"` slug (Amazon
/// Bedrock / Ergo). Declares the v1 capability set from the Codex driver
/// design; spawn / provision / permission / interception are implemented here.
#[derive(Default)]
pub struct CodexDriver {
    // Keep this type non-unit so callers can use `Default` uniformly with
    // stateful drivers without tripping clippy's unit-default lint.
    observe_timeout: Option<Duration>,
    hook_trust_binary: Option<PathBuf>,
    provider: CodexProvider,
}

impl CodexDriver {
    /// Construct a driver for `provider`. OpenAI is also [`Default`].
    pub const fn new(provider: CodexProvider) -> Self {
        Self {
            observe_timeout: None,
            hook_trust_binary: None,
            provider,
        }
    }

    /// Use an explicit CLI for hook-trust observation, such as the Bazel-pinned
    /// release in integration tests. The full trust handshake still runs.
    pub fn with_hook_trust_binary(hook_trust_binary: PathBuf) -> Self {
        Self {
            hook_trust_binary: Some(hook_trust_binary),
            ..Self::default()
        }
    }

    /// Construct a driver whose [`AgentDriver::write_permission_config`] uses
    /// `observe_timeout` for the `codex app-server` `hooks/list` trust
    /// observation instead of the production 10s deadline.
    pub fn with_observe_timeout(observe_timeout: Duration) -> Self {
        Self {
            observe_timeout: Some(observe_timeout),
            ..Self::default()
        }
    }

    /// Switch the model provider after other builder-style setters.
    pub fn with_provider(self, provider: CodexProvider) -> Self {
        Self { provider, ..self }
    }

    fn spawn_env(&self, codex_home: PathBuf) -> Vec<EnvDirective> {
        let mut env = vec![EnvDirective::Set(
            "CODEX_HOME".to_owned(),
            codex_home.display().to_string(),
        )];
        if self.provider == CodexProvider::Bedrock {
            env.push(EnvDirective::Set(
                "AWS_REGION".to_owned(),
                BEDROCK_AWS_REGION.to_owned(),
            ));
            env.push(EnvDirective::ExportFromFile(
                AWS_BEARER_TOKEN_BEDROCK_ENV.to_owned(),
                codex_home.join(BEDROCK_TOKEN_FILENAME),
            ));
        }
        env
    }
}

fn extract_codex_provider_limit(text: &str, now_epoch_s: i64) -> Option<crate::ProviderLimitSignal> {
    use crate::provider_limit::{ProviderLimitKind, contains_any, has_status_token, signal_from_text};
    // codex-cli 0.169.0 serialises CodexErrorInfo as snake_case
    // (`usage_limit_exceeded`, `session_budget_exceeded`,
    // `rate_limit_exceeded`, ...) and words the message with a typographic
    // apostrophe ("You\u{2019}ve hit your usage limit."). Fold curly quotes to
    // ASCII so one marker matches both spellings.
    let lower = text.replace(['\u{2018}', '\u{2019}'], "'").to_ascii_lowercase();
    // Rate-limit types (`rate_limit_exceeded`) stay RateLimit.
    if contains_any(
        &lower,
        &[
            "usage_limit_exceeded",
            "session_budget_exceeded",
            "usage_limit_reached",
            "usagelimitexceeded",
            "usage limit exceeded",
            "you've hit your usage limit",
            "you have hit your usage limit",
            "hit your usage limit",
            "credits_depleted",
            "credits depleted",
            "workspace_owner_usage_limit_reached",
        ],
    ) || (lower.contains("usage_limit") && lower.contains("reached"))
    {
        return Some(signal_from_text(ProviderLimitKind::QuotaExhausted, text, now_epoch_s));
    }
    if contains_any(
        &lower,
        &[
            "rate_limit_exceeded",
            "rate_limit_reached",
            "rate_limit",
            "rate limit",
            "too many requests",
        ],
    ) || has_status_token(&lower, "429")
        || lower.contains("http 429")
    {
        return Some(signal_from_text(ProviderLimitKind::RateLimit, text, now_epoch_s));
    }
    None
}

#[async_trait]
impl AgentDriver for CodexDriver {
    fn model_api_base_url(&self, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        match self.provider {
            CodexProvider::Bedrock => Some(BEDROCK_RUNTIME_BASE_URL.to_owned()),
            CodexProvider::OpenAi => {
                Some(env("OPENAI_BASE_URL").unwrap_or_else(|| "https://chatgpt.com/backend-api/codex".into()))
            }
        }
    }
    fn descriptor(&self) -> &DriverDescriptor {
        match self.provider {
            CodexProvider::OpenAi => &CODEX_DESCRIPTOR,
            CodexProvider::Bedrock => &BEDROCK_DESCRIPTOR,
        }
    }

    fn capabilities(&self) -> CapabilitySet {
        // Capability declaration for CodexDriver (v1) — design doc §Capability
        // declaration. Every omission below is deliberate; each notes its
        // absence disposition and why.
        //
        // Provided (all except ToolProvisioning + AwaitingInputSignal +
        // CommandOutcomeObservation):
        //   Spawn, WorkspaceProvisioning, PermissionPolicy, ModelAndEffortMenu,
        //   ProgressObservation, ToolUseInterception (deny-only), TurnBoundary,
        //   StructuredOutput, TranscriptAccess, ControlVerbs, PromptComposition.
        //
        // ToolUseInterception is **deny-only**: Codex PreToolUse accepts
        // `permissionDecision: deny` but rejects `allow` / `ask` / `updatedInput`
        // (verified codex-cli 0.145.0). The trait rewrite path is unreachable;
        // inline-`--body` editorial cases become Deny-with-reason.
        //
        // CommandOutcomeObservation — omitted → default Degrade (never
        // Synthesize). `progress_fidelity()` below declares `Rich` because
        // Codex's rollout carries a start/end boundary around every tool
        // call, same cadence as Claude's hooks — but that says nothing about
        // whether the end-of-command record reliably says the command
        // succeeded. The rollout's `exit_code`/`status` fields are only
        // sometimes present, can be dropped by the model's own
        // result-projection layer before the record is emitted, and become
        // unparseable once output is truncated. Declaring `Rich` alone would
        // let a scheduler assume a per-command success/failure guarantee
        // Codex does not actually carry; this omission is what keeps that
        // assumption from being made silently.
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
            // nothing). Codex has MCP/plugins/skills but Boss injects none;
            // declaring it would overclaim. Degrade is correct: no dispatch
            // refusal, no synthesised tooling.
            //
            // AwaitingInputSignal — omitted → default Degrade (never
            // Synthesize). The *old* reason for this omission has been
            // retired and must not be cited again: it argued that
            // `task_complete` means process exit is imminent rather than
            // "blocked on a human". That argument inverts under the bare
            // TUI, which is a persistent session — a Codex worker parked at
            // its composer genuinely *is* waiting for someone to type.
            //
            // The omission survives the inversion, for a different and
            // measured reason. This capability is a claim about the
            // `ProgressObservation` *stream*: that some record in it
            // positively means "blocked on a human", which
            // `LiveWorkerStateRegistry::apply_event` may then promote to
            // `WorkerActivity::WaitingForInput` on a `Notification`. Codex's
            // `Notification` vocabulary is fully enumerated by this driver's
            // own normaliser (`codex/progress.rs`), and every member of it
            // means something else:
            //
            //   * `UNOBSERVED_COMMAND_MARKER` — a tool call whose output
            //     record never arrived (engine-synthesised, not Codex's);
            //   * guard-trace notifications — this run's own PreToolUse
            //     decisions, replayed from the guard log;
            //   * a command-denial notice — a guard said no;
            //   * `turn aborted: <reason>` — an Esc/interrupt;
            //   * a fatal `task_complete.error` diagnostic — the provider
            //     failed and the turn is over.
            //
            // Not one of those means "waiting for a human". Binding the
            // capability to `Notification` would therefore promote a denied
            // command or an aborted turn into a fabricated WaitingForInput —
            // precisely what Grok's precedent refuses to do on the same
            // grounds (`grok.rs`, `AwaitingInputSignal` omission).
            //
            // The TUI liveness literals captured for the pivot (the `›`
            // composer prefix, the absence of `esc to interrupt`) do not
            // earn it either: those are *pane-render* strings for
            // `pane_monitor_spec`, read by scraping the terminal surface.
            // They are not records in the progress stream this capability
            // describes, so declaring it on their strength would be a
            // structural argument with no measured stream signal behind it.
            //
            // Nothing is lost by the omission. A parked composer already
            // reaches the engine as `WorkerActivity::Idle` via the turn
            // boundary, and `WorkerActivity::accepts_typed_input` treats
            // Idle and WaitingForInput alike, so pane delivery to a parked
            // Codex worker is unaffected. What stays unavailable is the
            // narrower claim "this worker is blocked *specifically* on a
            // human", which Codex does not report.
            //
            // This becomes earnable the moment Codex's stream carries a
            // record that means it — an interactive approval request, say —
            // at which point that record is the measured mapping.
        ])
    }

    fn launcher_starting_markers(&self) -> Vec<String> {
        // Recorded from the isolated Codex 0.161.0 onboarding picker.
        //
        // `Trust this folder?` is the folder-trust dialog, measured on
        // 0.160.1 and 0.169.0. Its selected row is `› 1. Trust and continue`,
        // and `›` is an agent marker, so without this entry the launcher
        // takes the dialog for the composer: it pastes the brief into the
        // dialog, which discards it, and its Return then accepts the dialog.
        //
        // This holds delivery only once the dialog is on screen. Codex draws
        // a provisional composer first and replaces it with the dialog, and a
        // brief delivered into that composer is lost all the same. What keeps
        // the dialog away is the trust the engine pre-stamps
        // (`render_config_toml`).
        [
            "Sign in with ChatGPT",
            "Sign in with Device Code",
            "Provide your own API key",
            "Sign in from another device",
            "Complete sign-in in your browser",
            CODEX_FOLDER_TRUST_DIALOG_MARKER,
        ]
        .map(String::from)
        .to_vec()
    }

    fn pane_monitor_spec(&self) -> Option<PaneMonitorSpec> {
        // Measured Codex TUI chrome; see `codex/pane_monitor.rs` for the
        // literals, their stability evidence, and why the startup banner
        // alone cannot carry agent detection.
        Some(pane_monitor::spec())
    }

    fn spawn_invocation(&self, request: SpawnRequest<'_>) -> SpawnPlan {
        self.spawn_invocation_with_options(request, &LaunchOptions::default())
    }

    fn spawn_invocation_with_options(&self, request: SpawnRequest<'_>, options: &LaunchOptions) -> SpawnPlan {
        // Empty/missing run_id: fall back to a non-empty leaf so CODEX_HOME
        // never resolves to the shared homes root. Production always passes
        // the execution id; fixtures may omit it.
        let run_id = request.run_id.filter(|id| !id.is_empty()).unwrap_or("unknown-run");
        let codex_home = codex_home_for_run(run_id).unwrap_or_else(|_| {
            // sanitize_run_id_for_home only fails on empty; unknown-run is safe.
            codex_homes_root().join("unknown-run")
        });
        let command = build_codex_command_with_options(&request, options);
        SpawnPlan {
            env: self.spawn_env(codex_home),
            command,
        }
    }

    /// Create the Boss-owned per-run `CODEX_HOME`, snapshot auth into it,
    /// write base `config.toml` (project trust + migration suppress), and
    /// write the initial prompt under the workspace-local config dir.
    ///
    /// Does **not** write PreToolUse hooks or stamp trust — that happens in
    /// [`Self::write_permission_config`] once guard scripts are materialised,
    /// so the trust gate hashes the exact final handler identity.
    ///
    /// Never points `CODEX_HOME` at the operator interactive `~/.codex`, and
    /// never scans or rewrites that tree except via the auth snapshot/adopt
    /// policy (byte-copy in, optional refresh adoption out).
    async fn provision_workspace(
        &self,
        workspace: &Path,
        prompt_text: &str,
        run_id: &str,
    ) -> anyhow::Result<Option<DriverRuntimeState>> {
        let codex_home = codex_home_for_run(run_id)
            .with_context(|| format!("resolving Boss-owned CODEX_HOME for run_id {run_id:?}"))?;
        crate::runtime_location::outside_workspace(&codex_home, workspace)?;
        fs::create_dir_all(&codex_home)
            .with_context(|| format!("creating Boss-owned CODEX_HOME {}", codex_home.display()))?;
        provision_durable_sessions(&codex_home, crate::HARNESS_CODEX, run_id)?;

        let runtime = match self.provider {
            CodexProvider::Bedrock => {
                let token = read_bedrock_bearer_token().ok_or_else(|| {
                    let path_desc = bedrock_token_store_path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| {
                            format!("~/Library/Application Support/Boss/{BEDROCK_SECRET_STORE_FILENAME}")
                        });
                    crate::DriverCredentialsUnavailable::new(
                        boss_protocol::DRIVER_SLUG_BEDROCK,
                        format!("Bedrock bearer token is missing or empty at {path_desc}"),
                    )
                })?;
                write_bedrock_token_file(&codex_home, &token)?;
                CodexRuntimeState::without_auth(codex_home.clone())
            }
            CodexProvider::OpenAi => {
                // Auth: SnapshotWithRefreshAdoption. Source is the operator auth
                // discovery path (or BOSS_CODEX_AUTH_SOURCE when set for tests);
                // refuse to use a symlink source (enforced inside the auth crate).
                let source_auth = resolve_auth_source_path();
                let snapshot = snapshot_auth_into_codex_home(&source_auth, &codex_home).with_context(|| {
                    format!(
                        "snapshotting codex auth from {} into {}",
                        source_auth.display(),
                        codex_home.display()
                    )
                })?;
                CodexRuntimeState::from_snapshot(codex_home.clone(), &snapshot)
            }
        };

        // Base config (hooks filled in by write_permission_config).
        let config_path = runtime.codex_home.join("config.toml");
        fs::write(&config_path, render_base_config_toml_for(workspace, self.provider))
            .with_context(|| format!("writing {}", config_path.display()))?;

        // Workspace-local config dir: initial prompt + gitignore. AGENTS.md
        // is written by `write_workspace_files` via the shared agent-rules
        // path (descriptor.agent_rules_filename) so the body stays in lockstep
        // with the Claude path's shared template.
        let config_dir = workspace.join(CODEX_DESCRIPTOR.config_dir);
        fs::create_dir_all(&config_dir).with_context(|| format!("creating {}", config_dir.display()))?;
        super::initial_prompt::warm_preflight().await?;
        super::initial_prompt::provision(&config_dir, &runtime.codex_home, prompt_text, self)?;
        let gitignore_path = config_dir.join(".gitignore");
        fs::write(&gitignore_path, CODEX_DIR_GITIGNORE)
            .with_context(|| format!("writing gitignore to {}", gitignore_path.display()))?;

        Ok(Some(runtime.to_driver_runtime_state()))
    }

    /// Adopt any mid-run auth refresh back into the source.
    ///
    /// Leaves the temporary Boss-owned `CODEX_HOME` for its existing reclaim
    /// policy. Its `sessions/` link already writes the full rollout into
    /// Boss-owned transcript storage, while auth and every other home file
    /// remain temporary. Disk reclaim later uses the recorded path only;
    /// it never scans `~/.codex` or infers a home from the engine environment.
    /// `boss-engine-codex-rollout-retention` and `codex_home_retention_sweep`
    /// own that reclaim policy. Idempotent: a missing home or missing runtime
    /// state is a pure no-op.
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
        let runtime = CodexRuntimeState::from_driver_runtime_state(state)?;
        let codex_home = &runtime.codex_home;

        // Containment check even though we do not delete here: a tampered
        // payload must surface loudly rather than quietly becoming a
        // retention candidate outside the Boss homes root.
        assert_codex_home_safe_to_delete(codex_home)?;

        if runtime.auth_policy.is_empty() {
            return Ok(());
        }

        // Rebuild the AuthSnapshot handle the auth crate expects for adopt.
        let snapshot = AuthSnapshot {
            auth_path: codex_home.join(boss_codex_auth::AUTH_JSON_NAME),
            fingerprint: boss_codex_auth::AuthFingerprint::from_stored(&runtime.auth_fingerprint),
            source_path: runtime.auth_source_path.clone(),
            policy: boss_codex_auth::AuthIsolationPolicy::SnapshotWithRefreshAdoption,
        };

        match adopt_refresh_if_newer(&snapshot, codex_home) {
            Ok(outcome) => {
                tracing::info!(
                    codex_home = %codex_home.display(),
                    ?outcome,
                    "codex auth: teardown adopt finished (home retained for policy reclaim)"
                );
            }
            Err(err) => {
                // Best-effort: log and leave the home for retention rather
                // than failing the caller's termination path.
                tracing::warn!(
                    codex_home = %codex_home.display(),
                    error = %err,
                    "codex auth: adopt_refresh_if_newer failed (home retained; non-fatal)"
                );
            }
        }

        Ok(())
    }

    /// Write sandbox/hook artifacts into the per-run `CODEX_HOME` and return
    /// the env/argv the spawn flow must apply.
    ///
    /// `dest_dir` is ignored for Codex: the authoritative home is the
    /// Boss-owned per-run path derived from `input.run_id`. Hooks are written
    /// and trust-attested here (not in `tool_use_interception_wiring`) so a
    /// refuse from the gate fails the spawn with a real error.
    async fn write_permission_config(
        &self,
        input: &PermissionInput,
        _dest_dir: &Path,
    ) -> anyhow::Result<PermissionArtifacts> {
        let codex_home = codex_home_for_run(&input.run_id).with_context(|| {
            format!(
                "CodexDriver::write_permission_config: resolving CODEX_HOME for run_id {:?}",
                input.run_id
            )
        })?;
        if !codex_home.exists() {
            bail!(
                "CodexDriver::write_permission_config: CODEX_HOME {} does not exist; \
                 call provision_workspace first",
                codex_home.display()
            );
        }

        let interception = ToolUseInterceptionConfig::from_permission_input(input);

        // When path/checkleft scripts are supplied via PermissionInput they
        // win; otherwise leave those guards off (remote / early unit tests).
        let (mut base_config, hook_cwd) = codex_hook_context(&input.workspace_path, self.provider);
        if matches!(input.worker_kind, WorkerKind::ReviewGuide | WorkerKind::Progression) {
            let socket = input.frontend_socket_path.as_deref().with_context(|| {
                format!(
                    "{} requires a bound frontend socket",
                    if input.worker_kind == WorkerKind::Progression {
                        "progression"
                    } else {
                        "review-guide"
                    }
                )
            })?;
            base_config = if input.worker_kind == WorkerKind::Progression {
                render_progression_config_for(&input.workspace_path, socket, self.provider)
            } else {
                render_review_guide_config_for(&input.workspace_path, socket, self.provider)
            };
        }
        let codex_bin = self.hook_trust_binary.clone().unwrap_or_else(resolve_codex_bin);
        write_hooks_and_attest(
            &codex_home,
            &hook_cwd,
            &base_config,
            &interception,
            input.worker_kind == WorkerKind::Progression,
            &codex_bin,
            self.observe_timeout,
        )?;

        let extra_args = codex_sandbox_extra_args(input.worker_kind, input.codex_sandbox_enforced);

        // Sandbox mode is the permission-policy artifact the spawn flow must
        // apply (see pane_spawn apply_permission_extra_args). `--strict-config`
        // stays on the spawn plan's base command (required flag contract).
        Ok(PermissionArtifacts {
            config_files: vec![codex_home.join("config.toml")],
            extra_args,
            env: vec![("CODEX_HOME".into(), codex_home.display().to_string())],
        })
    }

    fn progress_fidelity(&self) -> ProgressFidelity {
        // The rollout JSONL (`CodexRolloutProgressSession::normalize_rollout`)
        // carries a `response_item` function_call / function_call_output pair
        // around each tool call — same per-tool resolution as Claude's hooks
        // (Progress-Observation gap / ProgressFidelity docs). Tier is about
        // resolution (cadence), not transport, and it is not a claim about
        // per-command outcome fidelity — Codex correctly leaves
        // `Capability::CommandOutcomeObservation` undeclared above for that.
        ProgressFidelity::Rich
    }

    fn progress_ingress_kind(&self) -> crate::ProgressIngressKind {
        crate::ProgressIngressKind::AgentJsonlFile
    }

    fn progress_observation_wiring(&self, config: &ProgressObservationConfig) -> ProgressIngress {
        // Pane-hosted Codex stdout belongs to Ghostty's pty master; the engine
        // cannot read it from `shell_pid`. Codex independently writes a raw
        // rollout JSONL under the run-private CODEX_HOME, so the engine tails
        // that file and feeds it to the generic JSONL reader. Hooks remain the
        // ToolUseInterception transport only.
        //
        // `CODEX_HOME/sessions` is itself a symlink into Boss's durable
        // per-execution transcript store (`provision_durable_sessions`,
        // called from `provision_workspace` before this wiring runs), so it
        // fails `agent_jsonl_progress`'s `VerifiedRoot` symlink-root check —
        // that check exists to stop a compromised worker from swapping its
        // own watched root out from under the engine, and CODEX_HOME sits
        // inside the worker's write surface. Watch the resolved durable
        // directory directly instead: it is the real directory Boss itself
        // created, Codex still reaches it (and only it) through the
        // `sessions` link, and `VerifiedRoot` can hold it to a stable
        // identity across the run.
        let directory = transcript_store_root()
            .and_then(|root| durable_sessions_dir(&root, crate::HARNESS_CODEX, &config.run_id))
            .unwrap_or_else(|_| codex_homes_root().join("__invalid_run__").join("sessions"));
        ProgressIngress::AgentJsonlFile(AgentJsonlFileIngress {
            directory,
            filename_prefix: "rollout-".to_owned(),
            filename_suffix: ".jsonl".to_owned(),
            workspace_path: config.workspace_path.clone(),
        })
    }

    fn normalize_progress_event(&self, raw: &serde_json::Value) -> Result<WorkerEvent, NormalizeError> {
        // Stateless compatibility path for direct callers. Real ingestion
        // owns a durable per-reader session via `progress_session` below.
        CodexRolloutProgressSession::new(None, None, None).normalize_progress_event(raw)
    }

    fn progress_session(&self, config: &ProgressSessionConfig) -> Option<Box<dyn ProgressSessionNormalizer>> {
        let codex_home = config
            .run_id
            .as_deref()
            .and_then(|run_id| match codex_home_for_run(run_id) {
                Ok(home) => Some(home),
                Err(err) => {
                    tracing::warn!(run_id, %err, "codex: invalid run id for progress session");
                    None
                }
            });
        Some(Box::new(
            CodexRolloutProgressSession::new(
                config.run_id.clone(),
                config.identity_store.clone(),
                config.transcript_path.clone(),
            )
            // The guard trace and the arming attestation both live under
            // the same run-private CODEX_HOME the guards were armed in, so
            // the reader can only ever see its own run's decisions and can
            // only ever re-check its own run's chain.
            .with_codex_home(codex_home),
        ))
    }

    fn turn_boundary(&self, event: &WorkerEvent) -> Option<TurnEnd> {
        // The progress normaliser maps every terminal rollout envelope
        // (`task_complete`, `turn_aborted`, and a fatal `task_complete.error`)
        // to `WorkerEvent::Stop`, so the boundary is the same shape as
        // Claude's: Stop means the turn ended.
        //
        // `continuation: false` — re-reasoned for the persistent TUI, because
        // the premise it used to rest on ("`codex exec` does not re-enter
        // after a boundary") is gone: the session now continues, and the
        // process outlives every boundary it reports.
        //
        // The conclusion survives, on the field's actual definition rather
        // than on process lifetime. [`TurnEnd::continuation`] means "the
        // agent was already stopping and something pulled it back into
        // another turn" — Claude's `stop_hook_active`, and nothing else. It
        // is a property of *this* boundary, not of what happens afterwards.
        // Codex has no stop-hook mechanism at all: its hook surface is
        // PreToolUse-only, there is no record in the rollout that can mark a
        // `task_complete` as re-entrant, and a fresh prompt after a boundary
        // starts a new `task_started`/`task_complete` pair — a fresh idle
        // followed by a fresh turn, which is exactly `false`.
        //
        // A mid-turn prompt buffered by [`Self::mid_turn_pane_input`] does
        // not weaken this either. Such a prompt folds into the *running*
        // turn and produces no boundary of its own (measured; see that
        // method), so there is no extra `Stop` here that could need
        // distinguishing as a continuation — the risk runs the other way,
        // toward one boundary for two prompts, which the engine's
        // boundary-waiting paths handle rather than this declaration.
        match event {
            WorkerEvent::Stop {
                session_id,
                stop_reason,
                ..
            } => Some(TurnEnd {
                session_id: session_id.clone(),
                reason: *stop_reason,
                continuation: false,
            }),
            _ => None,
        }
    }

    fn tool_use_interception_wiring(&self, config: &ToolUseInterceptionConfig) -> ToolUseInterceptionWiring {
        // Real guardrails live in `$CODEX_HOME/config.toml` as
        // `[[hooks.PreToolUse]]` and are armed by
        // [`Self::write_permission_config`] (trust-attested). Returning Claude
        // settings-file shaped hooks here would put them into a JSON file
        // Codex never reads — a silent no-op of every guardrail.
        //
        // Empty return is honest *only because* write_permission_config is
        // the arming path and is required to succeed before spawn. If that
        // path is skipped, the worker must not run.
        let _ = config;
        ToolUseInterceptionWiring {
            pre_tool_use_hooks: Vec::new(),
        }
    }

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
            // Rollout tool completion is
            // `response_item.payload.output`, observed as either a string
            // (`function_call_output`) or text-content array
            // (`custom_tool_call_output`) — flattened by the same shared
            // helper cell classification uses, so capture and classification
            // can never see two different texts for one value. Not pretended
            // to be stdout's `aggregated_output`.
            output_text: flatten_tool_output_text(tool_response),
            command,
        })
    }

    fn agent_rules_preamble(&self, checkleft_pinned: bool) -> String {
        self.agent_rules_preamble_with_options(checkleft_pinned, &LaunchOptions::default())
    }

    fn agent_rules_preamble_with_options(&self, checkleft_pinned: bool, options: &LaunchOptions) -> String {
        let poll_yield_ms = options
            .codex_background_terminal_timeout_ms
            .unwrap_or(CODEX_DEFAULT_POLL_YIELD_MS);
        CODEX_AGENT_RULES_PREAMBLE_TEMPLATE
            .replace(
                "{checkleft}",
                crate::checkleft_preamble_sentence_for_options(checkleft_pinned, options.skip_prepush_checkleft_gate),
            )
            .replace("{poll_yield_ms}", &poll_yield_ms.to_string())
    }

    /// Codex does not read `.codex/AGENTS.md` at all (verified with `codex
    /// debug prompt-input`: a root or `$CODEX_HOME` `AGENTS.md` marker
    /// appears in the model-visible prompt input; a `.codex/AGENTS.md`
    /// marker does not). Route it to `$CODEX_HOME/AGENTS.md` instead — the
    /// same per-run home `provision_workspace` already creates, read as
    /// Codex's "user-level" instructions and concatenated ahead of any
    /// project-level `AGENTS.md` (confirmed both surface, separated by
    /// Codex's own `--- project-doc ---` marker). Writing there, rather than
    /// the workspace root, also means this file never touches the jj-tracked
    /// tree.
    fn agent_rules_destination(&self, _workspace: &Path, run_id: &str) -> PathBuf {
        codex_home_for_run(run_id)
            .unwrap_or_else(|_| codex_homes_root().join("unknown-run"))
            .join("AGENTS.md")
    }

    fn transcript_path_for_session(&self, raw: &serde_json::Value) -> Option<String> {
        // Transcript lookup requires the exact run home supplied when the
        // stdout reader creates its per-ingress progress session.
        let _ = raw;
        None
    }

    fn transcript_session(&self) -> Option<Box<dyn TranscriptSessionNormalizer>> {
        Some(Box::new(CodexTranscriptSession::default()))
    }

    fn transcript_containment_root(&self, run_id: &str) -> anyhow::Result<Option<PathBuf>> {
        let (homes_root, codex_home) = codex_homes_root_and_home_for_run(run_id)?;
        let sessions_path = codex_home.join("sessions");
        if let Some(root) = durable_transcript_containment_root(&sessions_path, crate::HARNESS_CODEX, run_id)? {
            return Ok(Some(root));
        }
        let sessions = verified_sessions_root(&homes_root, &codex_home).ok_or_else(|| {
            anyhow!(
                "Codex transcript root for run {run_id:?} is missing, replaced, or outside {}",
                homes_root.display()
            )
        })?;
        Ok(Some(sessions))
    }

    fn normalize_transcript_entry(&self, raw: serde_json::Value) -> serde_json::Value {
        normalize_rollout(raw)
    }

    fn extract_error_from_transcript(&self, _lines: &[serde_json::Value]) -> Option<String> {
        // Codex-specific API-error shapes are not extracted yet (ControlVerbs
        // hardening). None is the honest "no recognised halting error" answer,
        // not a claim that the run was clean.
        None
    }

    fn classify_error(&self, raw_output: &str) -> WorkerErrorClass {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        if let Some(signal) = self.extract_provider_limit(raw_output, now) {
            return signal.worker_error_class(now);
        }
        // Must not route through `classify_claude_error`. Provider quota and
        // rate-limit signals are classified above; every other Codex error
        // stays Indeterminate — RecoveryPolicy retries it, then escalates.
        WorkerErrorClass::Indeterminate
    }

    fn extract_provider_limit(&self, text: &str, now_epoch_s: i64) -> Option<crate::ProviderLimitSignal> {
        extract_codex_provider_limit(text, now_epoch_s)
    }

    /// Probes are typed into the tmux pane via `send-keys`, at a turn
    /// boundary or into the mid-turn composer, which the TUI buffers
    /// (see [`Self::mid_turn_pane_input`]).
    fn probe(&self) -> ProbeDelivery {
        ProbeDelivery::PaneText
    }

    /// Interrupt is Esc delivered into the tmux pane with `send-keys Escape`.
    /// Esc semantics on non-interactive `codex exec` are unvalidated.
    fn interrupt(&self) -> InterruptDelivery {
        InterruptDelivery::PaneEsc
    }

    /// One Escape; the abort is observable and arrives on the ordinary
    /// turn-boundary channel.
    ///
    /// Measured in `docs/investigations/ghostty-codex-pane-viability.md` Q5:
    /// a single Esc into the interactive TUI mid-turn produces a rollout
    /// `turn_aborted` (`reason: "interrupted"`), the process survives, and a
    /// follow-up turn submitted afterwards completes normally. This driver's
    /// own rollout normalizer ([`crate::codex::progress`]) turns that record
    /// into `Notification` + `Stop { stop_reason: Interrupted }`, so the turn
    /// end reaches the engine on the same channel a completed turn's does —
    /// [`TurnEndEvidence::TurnBoundarySignal`], with no recovery observer
    /// needed ([`Self::prepare_interrupt_recovery`] stays `None`).
    ///
    /// `confirm_window` is wider than Claude's because the evidence path is
    /// longer: the abort has to be appended to the rollout file and read back
    /// by the engine's rollout tail before the slot's activity moves, whereas
    /// Claude's `Stop` hook posts straight to the events socket.
    fn interrupt_plan(&self) -> Option<InterruptPlan> {
        Some(InterruptPlan {
            gesture: InterruptGesture {
                key: "Escape",
                presses: 1,
                press_interval: Duration::from_millis(120),
            },
            confirm_window: Duration::from_secs(8),
            max_attempts: 2,
            turn_end_evidence: TurnEndEvidence::TurnBoundarySignal,
        })
    }

    /// Stop is process-level only — same as Claude today.
    fn stop(&self) -> StopDelivery {
        StopDelivery::ProcessOnly
    }

    /// Reap is the universal SIGTERM→SIGKILL process-group ladder.
    fn reap(&self) -> ReapDelivery {
        ReapDelivery::ProcessGroup
    }

    /// The bare TUI buffers mid-turn pane input, **measured**, and the
    /// measurement carries a caveat that changes how the engine must treat
    /// the buffered prompt.
    ///
    /// **Evidence.** Text was injected into a live Codex TUI turn through the
    /// exact pane `submitText` path the engine uses, under a
    /// GhosttyKit-embedded surface
    /// (`docs/investigations/codex-tui-pivot-pricing-2026-07-30.md`, V4).
    /// Codex rendered its own first-class affordance —
    /// `Messages to be submitted after next tool call (press esc to interrupt
    /// and send immediately)` — queued the message, delivered it at the next
    /// tool-call boundary and answered it. Nothing landed in a tty line
    /// discipline and nothing was executed by a shell, which is the tty-leak
    /// hazard the `Rejects` default exists to prevent. The predecessor
    /// declaration was `Rejects` because `codex exec` ran one turn per
    /// process with stdin on `/dev/null` (ghostty-codex-pane-viability, Q2
    /// Layer D); that shape is retired, and this is the measurement it was
    /// standing in for.
    ///
    /// **Caveat — the buffered prompt folds into the running turn.** It is
    /// not deferred into a new one. The rollout for the measured session
    /// carried two `user_message` records but only one `task_started` and one
    /// `task_complete`, so the normaliser emits one `UserPromptSubmit` and
    /// one `Stop` for two prompts, and `event_msg/user_message` is an
    /// unmapped record in the progress dialect. A prompt delivered mid-turn
    /// is acted on but **produces no turn boundary of its own**: any engine
    /// path that waits for a boundary per delivered prompt would wait
    /// forever, and any path that counts turns undercounts. The measured run
    /// also showed the model answering the *newer* instruction and never
    /// emitting the original turn's answer.
    ///
    /// The transcript dialect is the exception worth knowing: the *transcript*
    /// normaliser does map `event_msg/user_message`, so a folded prompt is
    /// visible to a post-hoc transcript read even though it is invisible to
    /// the progress stream. That is what
    /// `ServerState::inject_pane_text_verified`'s transcript fallback and the
    /// probe-reply read have to lean on, since no `UserPromptSubmit` will
    /// ever arrive for the folded prompt.
    fn mid_turn_pane_input(&self) -> MidTurnPaneInput {
        MidTurnPaneInput::Buffers
    }

    /// One second, **measured**: the TUI treats keys that arrive in a burst
    /// as a paste, and a Return landing right behind them as a newline in it.
    ///
    /// `docs/investigations/codex-0.160.1-qualification-2026-10-06.md`
    /// ("Harness notes") records `tmux send-keys -l -- <text>` followed
    /// immediately by Return leaving the prompt in the composer with a
    /// newline inserted instead of submitting, on both 0.153.4 and 0.160.1,
    /// and a 1 s gap before Return submitting reliably. Without the gap a
    /// single-line probe typed into a parked pane sits in the composer and
    /// starts no turn, while the write itself succeeds.
    fn pane_submit_settle(&self) -> Duration {
        Duration::from_secs(1)
    }

    /// The bare TUI is a long-lived, multi-turn session — the retired
    /// `codex exec` shape was the one-turn-per-process outlier among Boss's
    /// drivers, not the norm: Claude asserts `Persistent` explicitly
    /// (`claude.rs`), and Grok takes it as the trait default. Flipping this
    /// from `OneTurnPerProcess` closes that gap; a foreground process exiting
    /// is now always a death for Codex too, exactly as it already is for
    /// Claude and Grok — see
    /// `docs/investigations/codex-tui-pivot-pricing-2026-07-30.md`.
    fn worker_process_lifetime(&self) -> WorkerProcessLifetime {
        WorkerProcessLifetime::Persistent
    }

    fn structured_output_wiring(
        &self,
        request: &StructuredOutputRequest<'_>,
    ) -> anyhow::Result<StructuredOutputArtifacts> {
        // Common-denominator env-file contract works for Codex today. Spawn /
        // StructuredOutput follow-on can extend this with `--output-schema` /
        // `--output-last-message` on top of the same path (prefer starting
        // from the default).
        Ok(default_structured_output_wiring(request))
    }

    fn structured_output_fallback(&self, kind: StructuredOutputKind, text: &str) -> Vec<FallbackCandidate> {
        match kind {
            // The probe in `finalize_pr_review_pass` tells a Codex reviewer
            // whose artifact write is blocked by the reviewer publish/no-write guard to end
            // its reply with the JSON in a fenced ```json block — that is
            // the *only* actionable channel it has (see
            // `docs/investigations/codex-review-eligibility-sandbox-and-structured-output-2026-07-31.md`).
            // `json_object_candidates` is driver-neutral (bare
            // fenced/balanced-object scraping, no Claude-specific
            // convention), so Codex rides the same extraction Claude uses
            // for this kind.
            StructuredOutputKind::ReviewResult => json_object_candidates(text),
            // No Codex-specific prose-scrape conventions for these kinds
            // yet. Empty Vec is the honest answer: primary channel is the
            // file contract (+ future --output-schema), not transcript
            // scraping.
            StructuredOutputKind::PrUrl
            | StructuredOutputKind::TriageDecision
            | StructuredOutputKind::Followups
            | StructuredOutputKind::PostmortemFollowups => Vec::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Auth source resolution (tests override via env)
// ---------------------------------------------------------------------------

/// Env override for the auth snapshot *source* (regular file). Tests point
/// this at a synthetic `auth.json` so the interactive home is never read.
pub const CODEX_AUTH_SOURCE_ENV: &str = "BOSS_CODEX_AUTH_SOURCE";

fn resolve_auth_source_path() -> PathBuf {
    if let Ok(path) = std::env::var(CODEX_AUTH_SOURCE_ENV) {
        let path = path.trim();
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    resolve_operator_auth_path()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[path = "codex_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "codex/config_compatibility_tests.rs"]
mod config_compatibility_tests;
