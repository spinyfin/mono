//! Amazon Bedrock workers hosted by the pinned opencode ACP runtime.

use anyhow::{Context, ensure};
use async_trait::async_trait;
use boss_protocol::{NormalizeError, WorkerEvent};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use crate::*;

mod config;
#[cfg(test)]
mod guard_replay_tests;
pub mod home;
#[cfg(test)]
mod ingress_tests;
pub mod launch_scope;
pub mod openrouter;
pub mod openrouter_models;
#[cfg(test)]
mod openrouter_tests;
pub mod profile;
mod progress;
#[cfg(test)]
mod progress_batching_tests;
#[cfg(test)]
mod tests;
mod transcript;

pub use home::{OpencodeProvisionOptions, OpencodeRuntimeState};
pub use launch_scope::check_launch_scope;
pub use profile::{BEDROCK_PROFILE, OPENROUTER_PROFILE, OpencodeModelSpec, OpencodeProviderProfile};

static TEXT_PROGRESS_BATCHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

static DURABLE_PROGRESS_ROOT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
static SKIP_LOW_REASONING_EFFORT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Mirror the runtime kill switch; already prepared readers retain their root.
pub fn set_durable_progress_root_enabled(enabled: bool) {
    DURABLE_PROGRESS_ROOT.store(enabled, std::sync::atomic::Ordering::Release);
}

/// Mirror the runtime kill switch for coalesced OpenCode text progress.
pub fn set_text_progress_batching_enabled(enabled: bool) {
    let scoped = crate::test_support::OPENCODE_TEXT_PROGRESS_BATCHING_OVERRIDE.with(|value| {
        if value.get().is_some() {
            value.set(Some(enabled));
            true
        } else {
            false
        }
    });
    if !scoped {
        TEXT_PROGRESS_BATCHING.store(enabled, std::sync::atomic::Ordering::Release);
    }
}

fn text_progress_batching_enabled() -> bool {
    crate::test_support::OPENCODE_TEXT_PROGRESS_BATCHING_OVERRIDE
        .with(|value| value.get())
        .unwrap_or_else(|| TEXT_PROGRESS_BATCHING.load(std::sync::atomic::Ordering::Acquire))
}

/// Whether new OpenCode homes render `reasoning: false` to suppress the
/// unqualified Amazon Nova `maxReasoningEffort = "low"` request field.
/// Mirrors the default-off `bedrock_opencode_skip_low_reasoning_effort` flag.
pub fn bedrock_opencode_skip_low_reasoning_effort_enabled() -> bool {
    crate::test_support::BEDROCK_OPENCODE_SKIP_LOW_REASONING_EFFORT_OVERRIDE
        .with(|value| value.get())
        .unwrap_or_else(|| SKIP_LOW_REASONING_EFFORT.load(std::sync::atomic::Ordering::Acquire))
}

/// Apply the runtime kill switch. When off (the default), newly rendered homes keep
/// `"reasoning": true` and the low-effort request shape.
pub fn set_bedrock_opencode_skip_low_reasoning_effort_enabled(enabled: bool) {
    let scoped = crate::test_support::BEDROCK_OPENCODE_SKIP_LOW_REASONING_EFFORT_OVERRIDE.with(|value| {
        if value.get().is_some() {
            value.set(Some(enabled));
            true
        } else {
            false
        }
    });
    if !scoped {
        SKIP_LOW_REASONING_EFFORT.store(enabled, std::sync::atomic::Ordering::Release);
    }
}

/// Mirror the OpenCode runtime kill switches from the engine flag store.
///
/// A switch the store does not register keeps its current value. These values
/// are process-wide, so a server built over a local flag registry must not
/// reset them for every other server in the process.
pub fn set_runtime_flags(flags: &boss_feature_flags::FeatureFlagsStore) {
    let mirror = |name: &str, set: fn(bool)| {
        if let Some(enabled) = flags.get(name) {
            set(enabled);
        }
    };
    mirror(
        boss_feature_flags::OPENCODE_TEXT_PROGRESS_BATCHING_FLAG,
        set_text_progress_batching_enabled,
    );
    mirror(
        boss_feature_flags::OPENCODE_DURABLE_PROGRESS_ROOT_FLAG,
        set_durable_progress_root_enabled,
    );
    mirror(
        boss_feature_flags::BEDROCK_OPENCODE_SKIP_LOW_REASONING_EFFORT_FLAG,
        set_bedrock_opencode_skip_low_reasoning_effort_enabled,
    );
    mirror(
        boss_feature_flags::OPENROUTER_OPENCODE_ACP_FLAG,
        openrouter::set_enabled,
    );
    mirror(
        boss_feature_flags::OPENROUTER_RESPONSE_HOST_CHECK_FLAG,
        openrouter::set_host_check_enabled,
    );
}

#[derive(Clone)]
pub struct OpencodeBedrockDriver {
    profile: &'static OpencodeProviderProfile,
    options: Option<OpencodeProvisionOptions>,
    durable_progress_root: Option<bool>,
}

impl Default for OpencodeBedrockDriver {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) fn resolve_runtime() -> Option<PathBuf> {
    let runtime = boss_engine_worker_bin::resolve_opencode_from_process()?;
    let host = boss_engine_worker_bin::resolve_boss_agent_host_from_process()?;
    (runtime.is_file() && host.is_file()).then_some(runtime)
}

fn binaries() -> anyhow::Result<(PathBuf, PathBuf)> {
    let runtime = OpencodeBedrockDriver::default()
        .local_binary_lookup()
        .host_path(|_| None)
        .context("packaged opencode 1.19.6 is unavailable")?;
    let host = boss_engine_worker_bin::resolve_boss_agent_host_from_process()
        .context("packaged boss-agent-host is unavailable")?;
    ensure!(
        runtime.is_file() && host.is_file(),
        "packaged ACP executables are missing"
    );
    Ok((runtime, host))
}

impl OpencodeBedrockDriver {
    pub const fn new() -> Self {
        Self {
            profile: &BEDROCK_PROFILE,
            options: None,
            durable_progress_root: None,
        }
    }

    pub const fn for_profile(profile: &'static OpencodeProviderProfile) -> Self {
        Self {
            profile,
            options: None,
            durable_progress_root: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_profile_options(
        profile: &'static OpencodeProviderProfile,
        options: OpencodeProvisionOptions,
    ) -> Self {
        Self {
            profile,
            options: Some(options),
            durable_progress_root: None,
        }
    }

    fn check_enabled(&self) -> anyhow::Result<()> {
        if self.profile.slug == boss_protocol::DRIVER_SLUG_OPENROUTER {
            openrouter::check_enabled()?;
        }
        Ok(())
    }

    /// Construct a driver bound to explicit provisioning paths rather than
    /// ambient process environment variables.
    pub fn with_provision_options(options: OpencodeProvisionOptions) -> Self {
        Self {
            profile: &BEDROCK_PROFILE,
            options: Some(options),
            durable_progress_root: None,
        }
    }

    /// Provider profile driving this opencode worker instance.
    pub const fn profile(&self) -> &'static OpencodeProviderProfile {
        self.profile
    }

    fn progress_directory(&self, run: &str) -> anyhow::Result<PathBuf> {
        let enabled = self
            .durable_progress_root
            .unwrap_or_else(|| DURABLE_PROGRESS_ROOT.load(std::sync::atomic::Ordering::Acquire));
        if !enabled {
            return Ok(self.home_for_run(run)?.join("sessions"));
        }
        // Provisioning links home/sessions to this directory before ingress
        // validation. Watch the trusted destination itself: resolving the
        // worker-writable alias would mask a replaced symlink from validation.
        let store = match &self.options {
            Some(options) => options.transcripts_root.clone(),
            None => crate::transcript_store::transcript_store_root()?,
        };
        crate::transcript_store::durable_sessions_dir(&store, self.profile.transcript_namespace, run)
    }

    // Durable Codex sessions identify retired Bedrock runs even after home reclaim.
    fn legacy_codex_root(&self, run: &str) -> Option<PathBuf> {
        if self.profile.slug != boss_protocol::DRIVER_SLUG_BEDROCK {
            return None;
        }
        let store = match &self.options {
            Some(opts) => opts.transcripts_root.clone(),
            None => crate::transcript_store::transcript_store_root().ok()?,
        };
        if crate::transcript_store::durable_sessions_dir(&store, self.profile.transcript_namespace, run)
            .ok()?
            .is_dir()
        {
            return None;
        }
        if let Some(opts) = &self.options {
            return crate::transcript_store::durable_transcript_containment_root_in(
                &opts.homes_root.join(run).join("sessions"),
                &opts.transcripts_root,
                HARNESS_CODEX,
                run,
            )
            .ok()
            .flatten();
        }
        crate::codex::CodexDriver::default()
            .transcript_containment_root(run)
            .ok()
            .flatten()
    }

    fn home_for_run(&self, run_id: &str) -> anyhow::Result<PathBuf> {
        match &self.options {
            Some(opts) => home::home_for_run_in(&opts.homes_root, run_id),
            None => home::home_for_run(run_id),
        }
    }

    fn socket_path(&self, home: &Path) -> PathBuf {
        home::socket_path_in(self.options.as_ref().map(|opts| opts.homes_root.as_path()), home)
    }

    fn spawn(&self, request: SpawnRequest<'_>) -> anyhow::Result<SpawnPlan> {
        self.check_enabled()?;
        ensure!(
            self.profile.descriptor.model_menu.accepts_model(request.model),
            "unsupported {} model",
            self.profile.label
        );
        ensure!(
            request.effort.is_none(),
            "{} does not expose a qualified effort knob",
            self.profile.display_name
        );
        let run = request.run_id.context("opencode requires a run id")?;
        let home = self.home_for_run(run)?;
        ensure!(
            home.join("guards.json").is_file(),
            "opencode guards have not been provisioned"
        );
        ensure!(
            home.join(self.profile.credential_filename).is_file(),
            "opencode token has not been provisioned"
        );
        let (runtime, host) = binaries()?;
        let env = match &self.options {
            Some(opts) => {
                let host_tools = crate::scoped_home::HostToolPaths::from_isolated_home(&opts.host_home);
                config::environment_with_for(self.profile, &home, &host_tools)
            }
            None => {
                let host_tools = crate::scoped_home::HostToolPaths::resolve()?;
                config::environment_with_for(self.profile, &home, &host_tools)
            }
        };
        let quote = |p: &Path| boss_ssh_transport::shell_quote(&p.display().to_string());
        Ok(SpawnPlan {
            env,
            command: format!(
                "exec {} --socket {} --journal {} -- {} acp\n",
                quote(&host),
                quote(&self.socket_path(&home)),
                quote(&home.join("sessions/acp-journal.jsonl")),
                quote(&runtime)
            ),
        })
    }
}

#[async_trait]
impl AgentDriver for OpencodeBedrockDriver {
    fn descriptor(&self) -> &DriverDescriptor {
        self.profile.descriptor
    }
    fn natively_owns_model(&self, _: &str) -> bool {
        false
    }
    fn model_api_base_url(&self, _: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        self.profile.default_api_base_url.map(str::to_owned)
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
            Capability::TranscriptAccess,
            Capability::StructuredOutput,
            Capability::CommandOutcomeObservation,
        ])
    }
    fn check_cli_admission(&self) -> anyhow::Result<()> {
        self.check_enabled()
            .map_err(|error| CliAdmissionRefusal(error.to_string()))?;
        binaries()
            .map(|_| ())
            .map_err(|error| CliAdmissionRefusal(error.to_string()).into())
    }
    fn remote_spawn_host_independent(&self) -> bool {
        launch_scope::check_launch_scope(self.profile.display_name, WorkerKind::Standard, true).is_ok()
    }
    fn local_binary_lookup(&self) -> LocalBinaryLookup {
        LocalBinaryLookup::Bundled {
            resolve: resolve_runtime,
        }
    }
    fn spawn_invocation(&self, request: SpawnRequest<'_>) -> SpawnPlan {
        self.spawn(request).unwrap_or_else(|e| SpawnPlan {
            env: vec![],
            command: format!(
                "printf '%s\\n' {} >&2; exit {}\n",
                boss_ssh_transport::shell_quote(&format!("opencode spawn refused: {e:#}")),
                crate::initial_prompt::BRIEF_NOT_DELIVERED_EXIT
            ),
        })
    }
    async fn provision_workspace(
        &self,
        workspace: &Path,
        prompt_text: &str,
        run_id: &str,
    ) -> anyhow::Result<Option<DriverRuntimeState>> {
        self.provision_workspace_for_model(workspace, prompt_text, run_id, ExecutionWorkspaceKind::Cube, None)
            .await
    }
    async fn provision_workspace_for_model(
        &self,
        workspace: &Path,
        _: &str,
        run_id: &str,
        _: ExecutionWorkspaceKind,
        model: Option<&str>,
    ) -> anyhow::Result<Option<DriverRuntimeState>> {
        self.check_enabled()?;
        let state = match &self.options {
            Some(opts) => home::provision_with_for_model(self.profile, workspace, run_id, opts, model)?,
            None => home::provision_for_model(self.profile, workspace, run_id, model)?,
        };
        Ok(Some(state.to_driver_runtime_state()))
    }
    async fn teardown_workspace(
        &self,
        _: Option<&Path>,
        _: &str,
        state: Option<&DriverRuntimeState>,
    ) -> anyhow::Result<()> {
        let Some(state) = state else {
            return Ok(());
        };
        if DriverRegistry::harness_from_runtime_state(state) == Some(HARNESS_CODEX) {
            let legacy = crate::codex::CodexRuntimeState::from_driver_runtime_state(state)?;
            crate::codex::teardown_legacy_bedrock_token(&legacy.codex_home)?;
        } else {
            let runtime = OpencodeRuntimeState::from_driver_runtime_state(state)?;
            home::teardown_with_for(self.profile, &runtime, self.options.as_ref())?;
        }
        Ok(())
    }
    async fn write_permission_config(&self, input: &PermissionInput, _: &Path) -> anyhow::Result<PermissionArtifacts> {
        let home = self.home_for_run(&input.run_id)?;
        config::permissions_in_for(self.profile, &home, input)
    }
    fn agent_rules_destination(&self, workspace: &Path, run: &str) -> PathBuf {
        self.home_for_run(run)
            .unwrap_or_else(|_| workspace.join(".opencode"))
            .join("AGENTS.md")
    }
    fn agent_rules_preamble(&self, checkleft_pinned: bool) -> String {
        self.agent_rules_preamble_with_options(checkleft_pinned, &LaunchOptions::default())
    }
    fn agent_rules_preamble_with_options(&self, checkleft_pinned: bool, options: &LaunchOptions) -> String {
        agent_rules_preamble!(
            "via an engine-owned ACP journal and guarded opencode tools.",
            "\nWrite short progress updates in one or two sentences when starting, when changing direction, \
             and at the end. Keep them brief, and do not write a message with every tool call.\n\nFor Bazel builds, tests and CI waits, set the shell tool's `timeout` parameter (not the `timeout` command) to at least 7200000 ms; a command that exceeds its limit is killed. Let a running Bazel command finish rather than killing and restarting it."
        )
        .replace(
            "{checkleft}",
            crate::checkleft_preamble_sentence_for_options(checkleft_pinned, options.skip_prepush_checkleft_gate),
        )
    }
    fn progress_fidelity(&self) -> ProgressFidelity {
        ProgressFidelity::Rich
    }
    fn progress_ingress_kind(&self) -> ProgressIngressKind {
        ProgressIngressKind::AgentJsonlFile
    }
    fn progress_observation_wiring(&self, config: &ProgressObservationConfig) -> ProgressIngress {
        ProgressIngress::AgentJsonlFile(AgentJsonlFileIngress {
            directory: self
                .progress_directory(&config.run_id)
                .expect("provisioned transcript store"),
            filename_prefix: "acp-journal".into(),
            filename_suffix: ".jsonl".into(),
            workspace_path: config.workspace_path.clone(),
        })
    }
    fn progress_file_binding(&self, run: &str) -> Option<Arc<dyn ProgressFileBinding>> {
        Some(Arc::new(progress::JournalBinding {
            journal: self.progress_directory(run).ok()?.join("acp-journal.jsonl"),
        }))
    }
    fn progress_session(&self, config: &ProgressSessionConfig) -> Option<Box<dyn ProgressSessionNormalizer>> {
        Some(Box::new(progress::OpencodeProgress::new(config)))
    }
    fn normalize_progress_event(&self, _: &Value) -> Result<WorkerEvent, NormalizeError> {
        Err(NormalizeError::UnknownEvent("ACP requires a journal session".into()))
    }
    fn turn_boundary(&self, event: &WorkerEvent) -> Option<TurnEnd> {
        match event {
            WorkerEvent::Stop {
                session_id,
                stop_reason,
                stop_hook_active,
            } => Some(TurnEnd {
                session_id: session_id.clone(),
                reason: *stop_reason,
                continuation: *stop_hook_active,
            }),
            _ => None,
        }
    }
    fn tool_use_interception_wiring(&self, _: &ToolUseInterceptionConfig) -> ToolUseInterceptionWiring {
        ToolUseInterceptionWiring::default()
    }
    fn transcript_path_for_session(&self, _: &Value) -> Option<String> {
        None
    }
    fn transcript_session(&self) -> Option<Box<dyn TranscriptSessionNormalizer>> {
        Some(Box::new(transcript::OpencodeTranscriptSession::default()))
    }
    fn transcript_containment_root(&self, run: &str) -> anyhow::Result<Option<PathBuf>> {
        if let Some(root) = self.legacy_codex_root(run) {
            return Ok(Some(root));
        }
        let link = self.home_for_run(run)?.join("sessions");
        match &self.options {
            Some(opts) => crate::transcript_store::durable_transcript_containment_root_in(
                &link,
                &opts.transcripts_root,
                self.profile.transcript_namespace,
                run,
            ),
            None => crate::transcript_store::durable_transcript_containment_root(
                &link,
                self.profile.transcript_namespace,
                run,
            ),
        }
    }
    fn normalize_transcript_entry(&self, raw: Value) -> Value {
        transcript::OpencodeTranscriptSession::default().normalize_transcript_entry(raw)
    }
    fn extract_error_from_transcript(&self, lines: &[Value]) -> Option<String> {
        boss_engine_transient_error::extract_flagged_worker_error(lines)
    }
    fn classify_error(&self, text: &str) -> WorkerErrorClass {
        (self.profile.error_classifier)(text)
    }
    fn extract_provider_limit(&self, text: &str, now_epoch_s: i64) -> Option<ProviderLimitSignal> {
        (self.profile.provider_limit_extractor)(text, now_epoch_s)
    }
    fn structured_output_fallback(
        &self,
        _: boss_engine_structured_output::StructuredOutputKind,
        _: &str,
    ) -> Vec<boss_engine_structured_output::fallback::FallbackCandidate> {
        vec![]
    }
    fn pane_conversation(&self, run: &str) -> Option<PaneConversation> {
        if self.legacy_codex_root(run).is_some() {
            return Some(PaneConversation::TerminalInterface);
        }
        let directory = self.progress_directory(run).ok();
        Some(PaneConversation::ConversationFeed {
            journal: directory.as_ref().map(|directory| directory.join("acp-journal.jsonl")),
            throttle_events: self
                .profile
                .throttle_sidecar_file
                .and_then(|file| directory.map(|directory| directory.join(file))),
            launch_credential: self
                .home_for_run(run)
                .ok()
                .map(|home| home.join(self.profile.credential_filename)),
        })
    }

    fn probe(&self) -> ProbeDelivery {
        ProbeDelivery::AcpPrompt
    }
    fn interrupt(&self) -> InterruptDelivery {
        InterruptDelivery::AcpCancel
    }
    fn interrupt_plan(&self) -> Option<InterruptPlan> {
        Some(InterruptPlan {
            gesture: None,
            confirm_window: Duration::from_secs(10),
            max_attempts: 2,
            turn_end_evidence: TurnEndEvidence::TurnBoundarySignal,
        })
    }
    fn stop(&self) -> StopDelivery {
        StopDelivery::AcpClose
    }
    fn acp_worker_launch(
        &self,
        state: Option<&DriverRuntimeState>,
        run: &str,
        workspace: &Path,
    ) -> Option<AcpWorkerLaunch> {
        let state = OpencodeRuntimeState::from_driver_runtime_state(state?).ok()?;
        let symlinked_usage = config::telemetry_home(&state.opencode_home).join("usage.jsonl");
        let usage_jsonl_path = match state.usage_jsonl_path {
            // Runs provisioned before durable sidecar resolution recorded the
            // `<opencode_home>/sessions/usage.jsonl` symlink alias alongside a
            // durable `journal_path`. Point sidecar readers at the real durable
            // directory so contained reads succeed on restart takeover too.
            Some(path) if path == symlinked_usage => state.journal_path.with_file_name("usage.jsonl"),
            Some(path) => path,
            // Older hosts keep writing to the original home after re-adoption.
            None => state.opencode_home.join("usage.jsonl"),
        };
        Some(AcpWorkerLaunch {
            socket_path: state.socket_path,
            journal_path: Some(state.journal_path),
            usage_jsonl_path: Some(usage_jsonl_path),
            throttle_sidecar_file: self.profile.throttle_sidecar_file,
            peer_pid: None,
            session_config: boss_engine_acp_worker::AcpSessionConfig::builder()
                .cwd(workspace.to_owned())
                .session_title(format!("boss-{run}"))
                .expected_agent_version(config::VERSION)
                .expected_model_option(state.model_option.as_deref().unwrap_or(self.profile.model.option))
                .build(),
        })
    }
}

// Generic ACP APIError is ambiguous; require explicit provider evidence.
fn is_permanent_provider_error(tokens: &[&str]) -> bool {
    has_token(tokens, "expiredtokenexception")
        || has_token(tokens, "accessdeniedexception")
        || has_token(tokens, "unauthorized")
        || has_sequence(tokens, &["invalid", "model"])
}

fn is_throttling_error(tokens: &[&str]) -> bool {
    has_token(tokens, "throttlingexception")
        || has_token(tokens, "throttling")
        || has_token(tokens, "toomanyrequests")
        || has_token(tokens, "toomanyrequestsexception")
        || has_sequence(tokens, &["too", "many", "requests"])
        || has_sequence(tokens, &["rate", "limit"])
        || has_token(tokens, "ratelimitexceeded")
        || has_status_code(tokens, "429")
}

fn extract_bedrock_provider_limit(text: &str, now_epoch_s: i64) -> Option<ProviderLimitSignal> {
    let lower = text.to_ascii_lowercase();
    let tokens = tokenize_error(&lower);
    if is_permanent_provider_error(&tokens) || !is_throttling_error(&tokens) {
        return None;
    }
    Some(crate::provider_limit::signal_from_text(
        crate::ProviderLimitKind::RateLimit,
        text,
        now_epoch_s,
    ))
}

fn classify_provider_error(text: &str) -> WorkerErrorClass {
    let text = text.to_ascii_lowercase();
    let tokens = tokenize_error(&text);
    // Permanent classes win on overlap: an auth failure that also mentions a
    // status or timeout must not be retried.
    if is_permanent_provider_error(&tokens) {
        return WorkerErrorClass::Permanent;
    }
    if is_throttling_error(&tokens)
        || has_token(&tokens, "serviceunavailable")
        || has_token(&tokens, "serviceunavailableexception")
        || has_sequence(&tokens, &["service", "unavailable"])
        || has_token(&tokens, "timeout")
        || has_token(&tokens, "etimedout")
        || has_sequence(&tokens, &["connection", "reset"])
        || has_token(&tokens, "econnreset")
        || has_status_code(&tokens, "503")
    {
        WorkerErrorClass::Transient
    } else {
        WorkerErrorClass::Indeterminate
    }
}

/// Split an error into lowercased alphanumeric words so status codes are
/// only recognised in context, never as a substring of an id, port, or count.
fn tokenize_error(text: &str) -> Vec<&str> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect()
}

fn has_token(tokens: &[&str], token: &str) -> bool {
    tokens.contains(&token)
}

fn has_sequence(tokens: &[&str], sequence: &[&str]) -> bool {
    tokens.windows(sequence.len()).any(|window| window == sequence)
}

fn has_status_code(tokens: &[&str], code: &str) -> bool {
    ["status", "statuscode", "http", "httpstatuscode"]
        .iter()
        .any(|prefix| has_sequence(tokens, &[prefix, code]))
        || has_sequence(tokens, &["status", "code", code])
        || has_sequence(tokens, &["error", "code", code])
        || has_sequence(tokens, &["code", code])
}

#[cfg(test)]
mod provider_limit_tests {
    use super::*;

    #[test]
    fn extracts_rate_limit_for_bedrock_429_and_throttling_errors() {
        let driver = OpencodeBedrockDriver::default();
        for sample in [
            "AI_RetryError: ThrottlingException: Too many requests, please wait before trying again.",
            r#"{"status":429,"message":"slow down"}"#,
            "HTTP 429 TooManyRequestsException",
        ] {
            let signal = driver
                .extract_provider_limit(sample, 1_000)
                .unwrap_or_else(|| panic!("expected rate-limit signal for {sample:?}"));
            assert_eq!(signal.kind, crate::ProviderLimitKind::RateLimit);
            assert_eq!(signal.worker_error_class(1_000), WorkerErrorClass::Transient);
        }
    }

    #[test]
    fn ignores_permanent_auth_503_and_incidental_429_digits() {
        let driver = OpencodeBedrockDriver::default();
        for sample in [
            "ExpiredTokenException while request hit status 429",
            "AccessDeniedException: ThrottlingException",
            "HTTP/1.1 503 Service Unavailable",
            "request id 4290 failed after 429 bytes",
            "Internal error: undefined: APIError",
        ] {
            assert!(
                driver.extract_provider_limit(sample, 1_000).is_none(),
                "unexpected provider limit for {sample:?}"
            );
        }
    }
}
