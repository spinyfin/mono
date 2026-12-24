//! `KiroDriver` — Kiro CLI (`kiro-cli` V3) worker driver entry point.
//!
//! Launches `kiro-cli chat --v3` on a local Mac inside a leased workspace with:
//! - a private per-run `KIRO_HOME` and scoped `HOME` delegating only minimum
//!   credential material (`Library/Application Support/kiro-cli` symlinked,
//!   never copied or opened),
//! - native `ask` mediation for files and mandatory `PreToolUse` shell checks
//!   before native shell `allow`, with `deny` on all twelve remaining leaf capabilities
//!   across the nine qualified tools (`includeMcpJson: false`,
//!   `includePowers: false`), enforced through the attested adapter over the
//!   shared Boss policy and guard chain,
//! - compatible-version (`kiro-cli >= 3.8.2` / `KAS >= 0.66.145`, same major), auth, and remote-host
//!   preflight gates,
//! - automatic updates disabled (`app.disableAutoupdates: true` + `KIRO_NO_AUTO_UPDATE=1`),
//! - a five-part configuration-integrity gate (digests, on-disk scopes,
//!   `KIRO_DUMP_CONFIGURATION`, in-session `/effort` when the model advertises
//!   a ladder plus `session.json`, and a fixed check line blocked by
//!   `UserPromptSubmit` exit 2) that holds back the private brief until the
//!   live session proves Boss's configuration is in force, plus first-turn
//!   `SessionStart` confirmation. Amazon Ergo records effort as unsupported
//!   rather than a fabricated rung.
//!
//! `$KIRO_HOME/sessions` is a symlink into Boss's durable per-execution
//! transcript store. [`KiroTranscriptSession`] normalises the native
//! `{id, timestamp, payload}` `messages.jsonl` dialect. Registered with a zero
//! default allocation; production traffic requires owner enablement after
//! end-to-end acceptance.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use async_trait::async_trait;
use boss_engine_codex_hook_trust::sha256_hex_prefixed;
use boss_engine_structured_output::StructuredOutputKind;
use boss_engine_structured_output::fallback::FallbackCandidate;
use boss_protocol::{NormalizeError, PaneMonitorSpec, WorkerEvent};
use boss_ssh_transport::shell_quote;

use super::{
    AgentDriver, Capability, CapabilitySet, DriverDescriptor, DriverRuntimeState, EnvDirective, ExecutionWorkspaceKind,
    ModelMenu, PermissionArtifacts, PermissionInput, ProgressFidelity, ProgressIngress, ProgressIngressKind,
    ProgressObservationConfig, ProviderLimitSignal, SettingsLogCheckSpec, SpawnPlan, SpawnRequest,
    ToolUseInterceptionConfig, ToolUseInterceptionWiring, TranscriptSessionNormalizer, TurnEnd, WorkerErrorClass,
};

use crate::transcript_store::durable_transcript_containment_root;

mod approval_watch;
pub mod classify_error;
pub mod compaction;
mod composer_text;
pub mod credit_rate_limit;
pub mod environment;
pub mod error_turn;
pub mod home;
pub mod integrity;
mod model_menu;
mod native_admission;
mod native_records;
pub mod pane_command;
mod pending_input;
pub mod permissions;
pub mod profile;
mod progress;
pub mod quota;
pub mod retry_log;
pub mod throttle_turn;
mod transcript;
mod turn_boundary;
mod turn_end_recovery;
pub mod turn_failure;
mod workspace;
#[cfg(test)]
mod workspace_tests;

#[cfg(test)]
mod approval_watch_tests;
#[cfg(test)]
mod brief_admission_tests;
#[cfg(test)]
mod composer_text_tests;
#[cfg(test)]
mod integrity_tests;
#[cfg(test)]
mod model_menu_tests;
#[cfg(test)]
mod permissions_tests;
#[cfg(test)]
mod progress_tests;
#[cfg(test)]
mod shell_guard_tests;
#[cfg(test)]
pub(crate) mod tests;
#[cfg(test)]
mod turn_attribution_tests;

pub use classify_error::{
    FALSE_POSITIVE_BUILDER_TOKEN_LOG, KIRO_LOGIN_REMEDY, KiroPreflightError, KiroPreflightFailureKind,
    classify_preflight_output,
};
pub(crate) use environment::KiroProcessEnvironment;
pub use environment::{
    ADMITTED_KAS_VERSION, ADMITTED_KIRO_CLI_VERSION, DISABLE_AUTO_UPDATE_ENV, DISABLE_AUTO_UPDATE_VALUE, KIRO_BIN_ENV,
    KIRO_SKIP_AUTH_PROBE_ENV, KIRO_SKIP_BINARY_ASSERT_ENV, KiroBinaryIdentity, KiroNotInstalled,
    parse_kiro_cli_version, refuse_remote_host, verify_admitted_cli_version, verify_kas_version_in_log,
};
pub(crate) use home::KIRO_HOMES_DIR_NAME;
pub use home::{
    BOSS_WORKER_RULES_FILENAME, KIRO_AUTH_DIR_ENV, KIRO_HOMES_ENV_TEST_LOCK, KIRO_HOMES_ROOT_ENV, KiroRuntimeState,
    assert_kiro_home_safe_to_delete, control_dir_for_run, dump_dir_for_run, kiro_home_for_run, kiro_homes_root,
    latest_kiro_log, probe_credentials, process_home_for_run, provision_kiro_home_with_kind, reclaim_kiro_run,
};
pub use integrity::{
    AUTH_POLICY_FILENAME, FORWARDER_BINARY_FILENAME, HANDSHAKE_BLOCKED_SCREEN_TEXT, INTEGRITY_MANIFEST_FILENAME,
    KiroIntegrityManifest, PERMISSION_ADAPTER_FILENAME, PRE_BRIEF_GATE_FILENAME, verify_first_turn_session_start,
    verify_merged_configuration_dump, verify_on_disk_scopes, verify_post_handshake, verify_pre_handshake,
    verify_runtime_state, verify_turn_boundary, workspace_root_key,
};
pub use permissions::{
    KiroAuthorizationProbeReport, install_kiro_permissions, permission_command, pre_tool_use_deny_only_command,
    verify_startup_authorization,
};
pub use profile::{
    AGENT_PROFILE_NAME, ALL_KIRO_CAPABILITIES, CLI_SETTINGS_JSON, DENIED_LEAF_KIRO_CAPABILITIES, EXCLUDED_KIRO_TOOLS,
    KIRO_PERMISSION_HOOK_TIMEOUT_SECS, KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS, QUALIFIED_KIRO_CAPABILITIES,
    QUALIFIED_KIRO_TOOLS,
};
use transcript::KiroTranscriptSession;

pub use model_menu::{
    KIRO_EFFORT_VALUES, KIRO_ERGO_MODEL, KIRO_OPUS_MODEL, KIRO_SONNET_MODEL, QUALIFIED_KIRO_MODELS,
    model_belongs_to_driver,
};

/// Namespace this driver's durable transcripts are filed under in Boss's
/// worker transcript store. Every caller that resolves, provisions, or grants
/// access to that directory must agree on it.
pub const TRANSCRIPT_DRIVER_SLUG: &str = "kiro";

/// Blocking dialog shown by `kiro-cli` when the host account is not logged in.
pub const LOGIN_DIALOG_MARKER: &str = "You are not logged in. Login now?";

/// Opening shared by both agent-version menus `kiro-cli` 3.x can show before
/// its terminal UI: the launch prompt (`Continue with V3` / `Stay on V2, …`)
/// and the launch notice for a machine that pinned V2 (`Switch to V3` /
/// `Keep V2`). Workers pass `--v3`, which selects the engine, so neither menu
/// is expected; if one appears the launcher refuses it at once instead of
/// answering it, because the V2/V3 choice belongs to the machine's owner.
pub const V3_LAUNCH_PROMPT_MARKER: &str = "Kiro CLI 3.0 is here.";

static KIRO_DESCRIPTOR: DriverDescriptor = DriverDescriptor {
    name: "kiro",
    harness: crate::HARNESS_KIRO,
    label: "Kiro",
    binary: "kiro-cli",
    config_dir: ".kiro",
    agent_rules_filename: BOSS_WORKER_RULES_FILENAME,
    initial_prompt_filename: "initial-prompt.txt",
    model_menu: ModelMenu {
        work_type_policy: None,
        resolve_model_effort: Some(model_menu::resolve_model_effort),
        engine_default: KIRO_ERGO_MODEL,
        effort_value_for_level: model_menu::effort_value_for_level,
        default_model_for_level: model_menu::default_model_for_level,
        model_for_reasoning: model_menu::model_for_reasoning,
        review_model_for_tier: model_menu::review_model_for_tier,
        design_investigation_model: Some(|_, _| model_menu::design_investigation_model()),
        investigation_routing: None,
        prompt_addendum_for_level: model_menu::prompt_addendum_for_level,
        model_requires_auto_permissions: model_menu::model_requires_auto_permissions,
        model_belongs_to_driver,
    },
};

const KIRO_AGENT_RULES_PREAMBLE_TEMPLATE: &str =
    agent_rules_preamble!("via Kiro hooks under an engine-owned per-run KIRO_HOME.", "");

/// Qualified Kiro CLI V3 worker driver with zero default allocation.
pub struct KiroDriver {
    reclaim_workspace: bool,
    early_compaction: bool,
}

impl Default for KiroDriver {
    fn default() -> Self {
        Self::with_workspace_reclamation(true)
    }
}

pub fn refuse_kiro_spawn(reason: &str) -> String {
    format!(
        "printf '%s\\n' {} >&2; exit {}\n",
        shell_quote(reason),
        crate::initial_prompt::BRIEF_NOT_DELIVERED_EXIT
    )
}

fn refuse_kiro_plan(env: Vec<EnvDirective>, reason: &str) -> SpawnPlan {
    SpawnPlan {
        env,
        command: refuse_kiro_spawn(reason),
    }
}

impl KiroDriver {
    pub fn with_workspace_reclamation(enabled: bool) -> Self {
        Self {
            reclaim_workspace: enabled,
            early_compaction: false,
        }
    }

    pub fn with_early_compaction(mut self, enabled: bool) -> Self {
        self.early_compaction = enabled;
        self
    }

    /// Build a [`SpawnPlan`] for resuming an existing parent `session_id` with
    /// `--resume-id`, rerunning the full pre-brief integrity gate and confirming
    /// in-session effort when the model advertises a ladder.
    pub fn spawn_resume_invocation(&self, request: SpawnRequest<'_>, resume_session_id: &str) -> SpawnPlan {
        self.spawn_resume_invocation_with_options(request, resume_session_id, crate::BoundaryControlOptions::default())
    }

    pub fn spawn_resume_invocation_with_options(
        &self,
        request: SpawnRequest<'_>,
        resume_session_id: &str,
        options: crate::BoundaryControlOptions,
    ) -> SpawnPlan {
        if resume_session_id.trim().is_empty() {
            return refuse_kiro_plan(Vec::new(), "kiro resume refused: empty resume_session_id");
        }
        self.build_spawn_plan(request, Some(resume_session_id), options)
    }

    fn build_spawn_plan(
        &self,
        request: SpawnRequest<'_>,
        resume_session_id: Option<&str>,
        options: crate::BoundaryControlOptions,
    ) -> SpawnPlan {
        let Some(run_id) = request.run_id.filter(|id| !id.is_empty()) else {
            return refuse_kiro_plan(
                Vec::new(),
                "kiro spawn refused: missing run_id; per-run KIRO_HOME cannot be resolved",
            );
        };

        if model_menu::is_auto_model(request.model) {
            return refuse_kiro_plan(
                Vec::new(),
                "kiro spawn refused: model \"auto\" is not admitted; an unobserved mid-session switch would leave credits unattributable to a model",
            );
        }
        if !model_belongs_to_driver(request.model) {
            return refuse_kiro_plan(
                Vec::new(),
                &format!(
                    "kiro spawn refused: unsupported model {:?}; only qualified models ({}) are admitted",
                    request.model,
                    QUALIFIED_KIRO_MODELS.join(", ")
                ),
            );
        }
        let request = SpawnRequest {
            model: model_menu::canonicalize_model(request.model).expect("admitted Kiro model"),
            ..request
        };
        if !model_menu::model_offers_effort(request.model)
            && let Some(effort) = request.effort
        {
            return refuse_kiro_plan(
                Vec::new(),
                &format!(
                    "kiro spawn refused: model {KIRO_ERGO_MODEL:?} offers no effort levels (requested {effort:?}); omit effort rather than fabricating a rung"
                ),
            );
        }
        if model_menu::model_offers_effort(request.model)
            && let Some(effort) = request.effort
            && !KIRO_EFFORT_VALUES.contains(&effort)
        {
            return refuse_kiro_plan(
                Vec::new(),
                &format!("kiro spawn refused: unsupported effort {effort:?}; expected one of {KIRO_EFFORT_VALUES:?}"),
            );
        }

        let (container, process_home, kiro_home, control_dir, dump_dir, runtime_dir, tmp_dir) = match (
            home::kiro_run_container_for_run(run_id),
            home::process_home_for_run(run_id),
            home::kiro_home_for_run(run_id),
            home::control_dir_for_run(run_id),
            home::dump_dir_for_run(run_id),
            home::runtime_dir_for_run(run_id),
            home::tmp_dir_for_run(run_id),
        ) {
            (Ok(c), Ok(ph), Ok(kh), Ok(ctrl), Ok(dump), Ok(rt), Ok(tmp)) => (c, ph, kh, ctrl, dump, rt, tmp),
            _ => {
                return refuse_kiro_plan(
                    Vec::new(),
                    &format!("kiro spawn refused: cannot resolve per-run paths for {run_id:?}"),
                );
            }
        };

        if !kiro_home.exists() || !process_home.exists() {
            return refuse_kiro_plan(
                Vec::new(),
                "kiro spawn refused: per-run KIRO_HOME is not provisioned; call provision_workspace first",
            );
        }

        if let Err(err) = home::validate_private_layout(&container, &process_home, &kiro_home, run_id) {
            return refuse_kiro_plan(
                Vec::new(),
                &format!("kiro spawn refused: private layout check failed: {err:#}"),
            );
        }

        let manifest_path = control_dir.join(INTEGRITY_MANIFEST_FILENAME);
        let manifest = match integrity::read_manifest(&manifest_path) {
            Ok(m) => m,
            Err(err) => {
                return refuse_kiro_plan(
                    Vec::new(),
                    &format!("kiro spawn refused: missing or invalid integrity manifest: {err:#}"),
                );
            }
        };

        let environment = match KiroProcessEnvironment::resolve(
            &process_home,
            &kiro_home,
            &runtime_dir,
            &dump_dir,
            &tmp_dir,
            manifest.binary_identity.executable_path.clone(),
        ) {
            Ok(env) => env,
            Err(err) => {
                return refuse_kiro_plan(
                    Vec::new(),
                    &format!("kiro spawn refused: environment resolution failed: {err:#}"),
                );
            }
        };
        let env = environment.directives();

        if !environment::skip_binary_assert() {
            match fs::read(&manifest.binary_identity.executable_path) {
                Ok(bytes) => {
                    let current_sha = sha256_hex_prefixed(&bytes);
                    if current_sha != manifest.binary_identity.sha256 {
                        return refuse_kiro_plan(
                            env,
                            &format!(
                                "kiro spawn refused: kiro-cli binary {} changed since preflight (expected {}, observed {current_sha})",
                                manifest.binary_identity.executable_path.display(),
                                manifest.binary_identity.sha256
                            ),
                        );
                    }
                }
                Err(err) => {
                    return refuse_kiro_plan(
                        env,
                        &format!(
                            "kiro spawn refused: kiro-cli binary {} unreadable: {err}",
                            manifest.binary_identity.executable_path.display()
                        ),
                    );
                }
            }
        }

        if !environment::skip_auth_probe() {
            let auth_source = home::resolve_host_kiro_auth_dir();
            if let Err(err) = home::validate_credential_bridge(&process_home, auth_source.as_deref()) {
                return refuse_kiro_plan(env, &err.to_string());
            }
        }

        if let Some(resume_id) = resume_session_id {
            let messages = match progress::KiroBinding(run_id.to_owned()).bound() {
                Ok(Some((bound, path))) if bound.session_id == resume_id => path,
                _ => {
                    return refuse_kiro_plan(
                        env,
                        "kiro resume refused: explicit id differs from the persisted parent binding",
                    );
                }
            };
            let session_exists = messages.with_file_name("session.json").is_file();
            if !session_exists {
                return refuse_kiro_plan(
                    env,
                    &format!(
                        "kiro resume refused: session {resume_id:?} does not exist in private KIRO_HOME; refusing to start a fresh conversation"
                    ),
                );
            }
        }

        let sealed = match integrity::seal_manifest_for_spawn(
            &control_dir,
            request.model,
            request.effort,
            resume_session_id,
            options,
        ) {
            Ok(m) => m,
            Err(err) => {
                return refuse_kiro_plan(
                    env,
                    &format!("kiro spawn refused: pre-launch integrity verification failed: {err:#}"),
                );
            }
        };
        if let Err(err) = integrity::verify_on_disk_scopes(&sealed) {
            return refuse_kiro_plan(
                env,
                &format!("kiro spawn refused: pre-launch scope verification failed: {err:#}"),
            );
        }

        for required in [
            "initial-prompt.py",
            "initial-prompt.json",
            "initial-prompt.txt",
            "kiro-exec.py",
            integrity::HOOK_SCRIPT_FILENAME,
            integrity::INTEGRITY_CHECK_SCRIPT_FILENAME,
            integrity::PERMISSION_ADAPTER_FILENAME,
            integrity::AUTH_POLICY_FILENAME,
            integrity::FORWARDER_BINARY_FILENAME,
            INTEGRITY_MANIFEST_FILENAME,
            PRE_BRIEF_GATE_FILENAME,
        ] {
            if !control_dir.join(required).is_file() {
                return refuse_kiro_plan(
                    env,
                    &format!(
                        "kiro spawn refused: {} is missing from the run control directory",
                        control_dir.join(required).display()
                    ),
                );
            }
        }

        if resume_session_id.is_some()
            && let Err(error) =
                turn_end_recovery::KiroControl::with_options(run_id.to_owned(), options).validate_resume()
        {
            return refuse_kiro_plan(env, &format!("kiro resume refused: {error:#}"));
        }

        SpawnPlan {
            env,
            command: pane_command::build_kiro_pane_command(
                environment.kiro_binary(),
                &control_dir,
                request.model,
                resume_session_id,
            ),
        }
    }
}

#[async_trait]
impl AgentDriver for KiroDriver {
    fn check_cli_admission(&self) -> anyhow::Result<()> {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path();
        home::prepare_cli_admission(
            &home::AdmissionDirectories {
                process_home: &root.join("home"),
                kiro_home: &root.join("kiro"),
                runtime_dir: &root.join("runtime"),
                dump_dir: &root.join("dump"),
                tmp_dir: &root.join("tmp"),
            },
            None,
        )
        .map(|_| ())
    }

    fn descriptor(&self) -> &DriverDescriptor {
        &KIRO_DESCRIPTOR
    }

    fn natively_owns_model(&self, model: &str) -> bool {
        model.eq_ignore_ascii_case(KIRO_ERGO_MODEL)
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::new([
            Capability::Spawn,
            Capability::WorkspaceProvisioning,
            Capability::PermissionPolicy,
            Capability::ToolUseInterception,
            Capability::ModelAndEffortMenu,
            Capability::ControlVerbs,
            Capability::ProgressObservation,
            Capability::TurnBoundary,
            Capability::PromptComposition,
            Capability::RestrictedWorkerPostures,
        ])
    }

    fn pane_monitor_spec(&self) -> Option<PaneMonitorSpec> {
        Some(PaneMonitorSpec {
            agent_markers: vec![
                "ask a question or describe a task".into(),
                "Kiro is working".into(),
                "Thinking... (esc to cancel)".into(),
            ],
            busy_markers: vec!["Kiro is working".into(), "Thinking... (esc to cancel)".into()],
            starting_markers: vec![
                "Launching...".into(),
                "• Initializing...".into(),
                "Initializing · type to queue a message".into(),
            ],
            prompt_prefixes: vec!["›".into()],
            idle_debounce_polls: 2,
            blocking_dialog_markers: vec![
                LOGIN_DIALOG_MARKER.into(),
                "requires approval".into(),
                V3_LAUNCH_PROMPT_MARKER.into(),
            ],
        })
    }

    fn credential_failure_for_dialog(&self, marker: &str) -> Option<crate::DriverCredentialsUnavailable> {
        (marker == LOGIN_DIALOG_MARKER)
            .then(|| crate::DriverCredentialsUnavailable::new("kiro", "CLI requested sign-in"))
    }

    fn launcher_starting_markers(&self) -> Vec<String> {
        vec![
            "Launching...".into(),
            "• Initializing...".into(),
            "Initializing · type to queue a message".into(),
            LOGIN_DIALOG_MARKER.into(),
        ]
    }

    fn settings_log_check(&self) -> Option<SettingsLogCheckSpec> {
        Some(SettingsLogCheckSpec {
            verify: integrity::verify_runtime_state,
        })
    }

    fn uses_pre_brief_gate(&self) -> bool {
        true
    }

    fn delivery_home(&self, workspace: &Path, run_id: &str) -> PathBuf {
        home::control_dir_for_run(run_id)
            .unwrap_or_else(|_| crate::initial_prompt::delivery_home(&workspace.join(self.descriptor().config_dir)))
    }

    fn spawn_invocation(&self, request: SpawnRequest<'_>) -> SpawnPlan {
        self.spawn_invocation_with_options(request, &crate::LaunchOptions::default())
    }

    fn spawn_invocation_with_options(&self, request: SpawnRequest<'_>, options: &crate::LaunchOptions) -> SpawnPlan {
        let options = options.boundary_control.unwrap_or_default();
        let bound = request
            .run_id
            .map(|run_id| progress::KiroBinding(run_id.to_owned()).bound())
            .transpose();
        match bound {
            Ok(Some(Some((bound, _)))) => self.build_spawn_plan(request, Some(&bound.session_id), options),
            Ok(_) => self.build_spawn_plan(request, None, options),
            Err(error) => refuse_kiro_plan(Vec::new(), &format!("kiro resume binding invalid: {error:#}")),
        }
    }

    async fn provision_workspace(
        &self,
        workspace: &Path,
        prompt_text: &str,
        run_id: &str,
    ) -> anyhow::Result<Option<DriverRuntimeState>> {
        self.provision_workspace_with_kind(workspace, prompt_text, run_id, ExecutionWorkspaceKind::Cube)
            .await
    }

    async fn provision_workspace_with_kind(
        &self,
        workspace: &Path,
        prompt_text: &str,
        run_id: &str,
        kind: ExecutionWorkspaceKind,
    ) -> anyhow::Result<Option<DriverRuntimeState>> {
        // Kiro's composer rewrites some characters before Boss's prompt hook
        // checks the brief against its admitted digest; send the rewritten
        // form so the brief is admitted as written.
        let (ws, prompt, run) = (
            workspace.to_path_buf(),
            composer_text::composer_stable(prompt_text),
            run_id.to_owned(),
        );
        let reclaim_workspace = self.reclaim_workspace;
        let early_compaction = self.early_compaction;
        let runtime = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let runtime =
                home::provision_with_options(&ws, &prompt, &run, kind, false, reclaim_workspace, early_compaction)?;
            pending_input::initialize(&runtime.control_dir, &prompt)?;
            fs::create_dir_all(runtime.kiro_home.join("sessions"))?;
            Ok(runtime)
        })
        .await
        .context("kiro workspace provisioning task did not complete")?
        .with_context(|| format!("provisioning Boss-owned Kiro HOME for run_id {run_id:?}"))?;
        Ok(Some(runtime.to_driver_runtime_state()))
    }

    async fn teardown_workspace(
        &self,
        _workspace: Option<&Path>,
        run_id: &str,
        runtime_state: Option<&DriverRuntimeState>,
    ) -> anyhow::Result<()> {
        let Some(state) = runtime_state else {
            return Ok(());
        };
        let runtime = KiroRuntimeState::from_driver_runtime_state(state)?;
        crate::BoundaryControl::stop_delivery(&turn_end_recovery::KiroControl::new(run_id.to_owned()))?;
        home::reclaim_with_workspace(&runtime, self.reclaim_workspace)
    }

    async fn write_permission_config(
        &self,
        input: &PermissionInput,
        _dest_dir: &Path,
    ) -> anyhow::Result<PermissionArtifacts> {
        environment::refuse_remote_host(input.is_remote, "write_permission_config")?;

        let render_input = input.clone();
        tokio::task::spawn_blocking(move || permissions::install_kiro_permissions(&render_input))
            .await
            .context("kiro permission rendering task did not complete")?
    }

    fn progress_fidelity(&self) -> ProgressFidelity {
        ProgressFidelity::Rich
    }

    fn progress_observation_wiring(&self, config: &ProgressObservationConfig) -> ProgressIngress {
        let directory = match home::kiro_home_for_run(&config.run_id)
            .and_then(|home| home::verified_sessions_dir(&home, &config.run_id))
        {
            Ok(directory) => directory,
            Err(error) => {
                tracing::error!(run_id = %config.run_id, %error, "Kiro progress observation refused");
                return ProgressIngress::HookCallback(crate::ProgressObservationWiring {
                    destination: crate::HookWiringDestination::DriverOwned,
                    ..Default::default()
                });
            }
        };
        ProgressIngress::AgentJsonlFile(crate::AgentJsonlFileIngress {
            directory,
            filename_prefix: "messages".into(),
            filename_suffix: ".jsonl".into(),
            workspace_path: config.workspace_path.clone(),
        })
    }

    fn progress_ingress_kind(&self) -> ProgressIngressKind {
        ProgressIngressKind::AgentJsonlFile
    }

    fn progress_file_binding(&self, run_id: &str) -> Option<std::sync::Arc<dyn crate::ProgressFileBinding>> {
        Some(progress::binding(run_id))
    }

    fn progress_session(
        &self,
        config: &crate::ProgressSessionConfig,
    ) -> Option<Box<dyn crate::ProgressSessionNormalizer>> {
        Some(Box::new(progress::KiroProgress::new(config)))
    }

    fn pane_conversation(&self, _run_id: &str) -> Option<crate::PaneConversation> {
        Some(crate::PaneConversation::TerminalInterface)
    }

    fn probe(&self) -> crate::ProbeDelivery {
        crate::ProbeDelivery::PaneText
    }

    fn interrupt(&self) -> crate::InterruptDelivery {
        crate::InterruptDelivery::PaneEsc
    }

    fn interrupt_plan(&self) -> Option<crate::InterruptPlan> {
        Some(turn_end_recovery::PLAN)
    }

    fn prepare_pane_text<'a>(&self, text: &'a str) -> std::borrow::Cow<'a, str> {
        composer_text::composer_stable(text).into()
    }

    fn boundary_control(&self, run_id: &str) -> Option<Box<dyn crate::BoundaryControl>> {
        self.boundary_control_with_options(run_id, crate::BoundaryControlOptions::default())
    }

    fn boundary_control_with_options(
        &self,
        run_id: &str,
        options: crate::BoundaryControlOptions,
    ) -> Option<Box<dyn crate::BoundaryControl>> {
        Some(Box::new(turn_end_recovery::KiroControl::with_options(run_id, options)))
    }

    fn normalize_progress_event(&self, raw: &serde_json::Value) -> Result<WorkerEvent, NormalizeError> {
        if matches!(
            raw["hook_event_name"].as_str(),
            Some("Stop" | "SessionEnd" | "SessionStart" | "UserPromptSubmit")
        ) {
            return Err(NormalizeError::UnknownEvent(
                "Kiro lifecycle hooks require native turn correlation".into(),
            ));
        }
        normalize_kiro_progress_event(raw)
    }

    fn turn_boundary(&self, event: &WorkerEvent) -> Option<TurnEnd> {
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
        ToolUseInterceptionWiring::default()
    }

    fn agent_rules_preamble(&self, checkleft_pinned: bool) -> String {
        self.agent_rules_preamble_with_options(checkleft_pinned, &crate::LaunchOptions::default())
    }

    fn agent_rules_preamble_with_options(&self, checkleft_pinned: bool, options: &crate::LaunchOptions) -> String {
        KIRO_AGENT_RULES_PREAMBLE_TEMPLATE.replace(
            "{checkleft}",
            crate::checkleft_preamble_sentence_for_options(checkleft_pinned, options.skip_prepush_checkleft_gate),
        )
    }

    fn attest_worker_rules(&self, run_id: &str) -> std::io::Result<()> {
        let control_dir = control_dir_for_run(run_id).map_err(std::io::Error::other)?;
        integrity::attest_worker_rules(&control_dir).map_err(std::io::Error::other)
    }

    fn agent_rules_destination(&self, workspace: &Path, run_id: &str) -> PathBuf {
        home::agent_rules_path_for_run(run_id).unwrap_or_else(|_| {
            workspace
                .join(self.descriptor().config_dir)
                .join(self.descriptor().agent_rules_filename)
        })
    }

    fn transcript_path_for_session(&self, _raw: &serde_json::Value) -> Option<String> {
        // Measured kiro-cli 3.8.1 hook stdin is `{session_id, hook_event_name, cwd}`
        // and carries no transcript path. The progress session's bound-session
        // `messages.jsonl` is the sole source.
        None
    }

    fn transcript_session(&self) -> Option<Box<dyn TranscriptSessionNormalizer>> {
        Some(Box::new(KiroTranscriptSession::default()))
    }

    fn transcript_containment_root(&self, run_id: &str) -> anyhow::Result<Option<PathBuf>> {
        let kiro_home = home::kiro_home_for_run(run_id)?;
        durable_transcript_containment_root(&kiro_home.join("sessions"), TRANSCRIPT_DRIVER_SLUG, run_id)
    }

    fn normalize_transcript_entry(&self, raw: serde_json::Value) -> serde_json::Value {
        transcript::normalize_native_record(raw)
    }

    fn extract_error_from_transcript(&self, lines: &[serde_json::Value]) -> Option<String> {
        // A new native turn supersedes the previous turn's provider error,
        // even before its first assistant/tool record has been flushed.
        let start = lines
            .iter()
            .rposition(|line| line["subtype"] == "turn_start")
            .unwrap_or(0);
        boss_engine_transient_error::extract_flagged_worker_error(&lines[start..])
    }

    fn classify_error(&self, raw_output: &str) -> WorkerErrorClass {
        classify_error::classify_kiro_error(raw_output)
    }

    fn extract_provider_limit(&self, text: &str, now_epoch_s: i64) -> Option<ProviderLimitSignal> {
        classify_error::extract_kiro_provider_limit(text, now_epoch_s)
    }

    fn last_error_lines(&self, run_id: &str) -> Option<String> {
        let kiro_home = home::kiro_home_for_run(run_id).ok()?;
        let latest = home::latest_kiro_log(&kiro_home).ok().flatten()?;
        let raw = fs::read_to_string(latest).ok()?;
        let cleaned = classify_error::strip_false_positive_auth_lines(&raw);
        let tail: Vec<&str> = cleaned
            .lines()
            .filter(|line| line.contains("\"level\":\"error\"") || line.contains("\"level\":\"warn\""))
            .rev()
            .take(20)
            .collect();
        if tail.is_empty() {
            return None;
        }
        let joined: String = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
        Some(crate::redact_diagnostic(&joined))
    }

    fn structured_output_fallback(&self, _kind: StructuredOutputKind, _text: &str) -> Vec<FallbackCandidate> {
        Vec::new()
    }
}

fn normalize_kiro_progress_event(raw: &serde_json::Value) -> Result<WorkerEvent, NormalizeError> {
    if approval_watch::adapter_reported_failure(raw) {
        return Err(NormalizeError::Malformed(
            "Kiro PermissionRelayFailure requires the run-bound progress session".into(),
        ));
    }
    let Some(obj) = raw.as_object() else {
        return boss_protocol::normalize_hook_event(raw);
    };
    let Some(event_name) = obj.get("hook_event_name").and_then(|v| v.as_str()) else {
        return boss_protocol::normalize_hook_event(raw);
    };
    if !matches!(event_name, "PermissionRequest" | "PreToolUse" | "PostToolUse") {
        return boss_protocol::normalize_hook_event(raw);
    }

    let mut cloned = obj.clone();
    if event_name == "PermissionRequest" {
        cloned.insert(
            "hook_event_name".to_owned(),
            serde_json::Value::String("PreToolUse".to_owned()),
        );
    }
    let native_tool = obj
        .get("tool_name")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();
    let canonical_tool = obj
        .get("canonical_tool_name")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| profile::canonical_kiro_tool_name(&native_tool))
        .to_owned();
    cloned.insert("tool_name".to_owned(), serde_json::Value::String(canonical_tool));

    let mut input_map = obj
        .get("tool_input")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    if !native_tool.is_empty() {
        input_map
            .entry("kiro_tool_name".to_owned())
            .or_insert_with(|| serde_json::Value::String(native_tool.clone()));
    }
    if let Some(target_file) = input_map.get("targetFile").and_then(|v| v.as_str()).map(str::to_owned) {
        input_map
            .entry("file_path".to_owned())
            .or_insert_with(|| serde_json::Value::String(target_file));
    } else if let Some(path) = input_map.get("path").and_then(|v| v.as_str()).map(str::to_owned) {
        input_map
            .entry("file_path".to_owned())
            .or_insert_with(|| serde_json::Value::String(path));
    }
    if let Some(operands) = obj.get("effective_operands") {
        input_map
            .entry("effective_operands".to_owned())
            .or_insert_with(|| operands.clone());
    }
    if let Some(permission) = obj.get("permission") {
        input_map
            .entry("permission".to_owned())
            .or_insert_with(|| permission.clone());
    }
    cloned.insert("tool_input".to_owned(), serde_json::Value::Object(input_map));

    boss_protocol::normalize_hook_event(&serde_json::Value::Object(cloned))
}
