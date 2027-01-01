//! Shared test fixture for crates that need an [`AgentDriver`] stand-in
//! without a second real driver implementation. Unconditionally compiled
//! (not `#[cfg(test)]`) so downstream crates can depend on it from their own
//! `[dev-dependencies]`; this crate's own unit tests use the same fixture.

use std::path::Path;

pub(crate) mod bedrock;
pub mod openrouter;
pub use bedrock::{BedrockInputsOverride, bedrock_inputs_override};
pub(crate) mod transcripts;
pub use transcripts::{ThreadTranscriptStoreOverride, transcript_store_thread_override};

#[cfg(test)]
pub(crate) mod python_batch;

use async_trait::async_trait;
use boss_engine_structured_output::StructuredOutputKind;
use boss_engine_structured_output::fallback::FallbackCandidate;
use boss_protocol::{NormalizeError, WorkerEvent};

use super::{
    AgentDriver, CapabilitySet, DriverDescriptor, DriverRuntimeState, HookWiringDestination, ModelMenu,
    PermissionArtifacts, PermissionInput, PostHocInterceptionFn, ProgressFidelity, ProgressIngress,
    ProgressIngressKind, ProgressObservationConfig, ProgressObservationWiring, SpawnPlan, SpawnRequest,
    ToolUseInterceptionConfig, ToolUseInterceptionWiring, TurnEnd, WorkerErrorClass, WorkerProcessLifetime,
};

thread_local! {
    pub(crate) static OPENCODE_TEXT_PROGRESS_BATCHING_OVERRIDE: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
    pub(crate) static OPENCODE_HOMES_OVERRIDE: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
    pub(crate) static BEDROCK_OPENCODE_SKIP_LOW_REASONING_EFFORT_OVERRIDE: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
    pub(crate) static OPENCODE_TEXT_PROGRESS_BATCHING_OVERRIDE: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
    pub(crate) static AGY_HELIUM_DEFAULT_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    pub(crate) static RESTRICTED_POSTURE_GATE_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    pub(crate) static CLAUDE_CONFIG_PATH: std::cell::RefCell<Option<std::path::PathBuf>> = const {
        std::cell::RefCell::new(None)
    };
}

/// Per-thread private homes root, usable by downstream lifecycle tests.
pub struct OpencodeHomesOverride {
    prior: Option<std::path::PathBuf>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}
pub fn opencode_homes_override(path: &Path) -> OpencodeHomesOverride {
    OpencodeHomesOverride {
        prior: OPENCODE_HOMES_OVERRIDE.with(|v| v.replace(Some(path.to_owned()))),
        _thread: std::marker::PhantomData,
    }
}
impl Drop for OpencodeHomesOverride {
    fn drop(&mut self) {
        OPENCODE_HOMES_OVERRIDE.with(|v| v.replace(self.prior.take()));
    }
}

/// Thread-scoped switch for the `bedrock_opencode_skip_low_reasoning_effort` flag.
pub struct BedrockOpencodeSkipLowReasoningEffortOverride {
    prior: Option<bool>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

pub fn bedrock_opencode_skip_low_reasoning_effort_override(
    enabled: bool,
) -> BedrockOpencodeSkipLowReasoningEffortOverride {
    BedrockOpencodeSkipLowReasoningEffortOverride {
        prior: BEDROCK_OPENCODE_SKIP_LOW_REASONING_EFFORT_OVERRIDE.with(|value| value.replace(Some(enabled))),
        _thread: std::marker::PhantomData,
    }
}

impl Drop for BedrockOpencodeSkipLowReasoningEffortOverride {
    fn drop(&mut self) {
        BEDROCK_OPENCODE_SKIP_LOW_REASONING_EFFORT_OVERRIDE.with(|value| value.set(self.prior));
    }
}

/// Thread-scoped switch for the `opencode_text_progress_batching` flag.
pub struct OpencodeTextProgressBatchingOverride {
    prior: Option<bool>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

pub fn opencode_text_progress_batching_override(enabled: bool) -> OpencodeTextProgressBatchingOverride {
    OpencodeTextProgressBatchingOverride {
        prior: OPENCODE_TEXT_PROGRESS_BATCHING_OVERRIDE.with(|value| value.replace(Some(enabled))),
        _thread: std::marker::PhantomData,
    }
}

impl Drop for OpencodeTextProgressBatchingOverride {
    fn drop(&mut self) {
        OPENCODE_TEXT_PROGRESS_BATCHING_OVERRIDE.with(|value| value.set(self.prior));
    }
}

/// Thread-scoped switch for the `restricted_posture_driver_gate` flag.
pub struct RestrictedPostureGateOverride {
    prior: Option<bool>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

pub fn restricted_posture_gate_override(enabled: bool) -> RestrictedPostureGateOverride {
    RestrictedPostureGateOverride {
        prior: RESTRICTED_POSTURE_GATE_OVERRIDE.with(|value| value.replace(Some(enabled))),
        _thread: std::marker::PhantomData,
    }
}

impl Drop for RestrictedPostureGateOverride {
    fn drop(&mut self) {
        RESTRICTED_POSTURE_GATE_OVERRIDE.with(|value| value.set(self.prior));
    }
}

/// Thread-scoped switch for current-thread runtime tests of the
/// `agy_helium_default` flag. Set/unset RPCs update this override instead of
/// racing unrelated tests' process-wide selection.
pub struct AgyHeliumDefaultOverride {
    prior: Option<bool>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

pub fn agy_helium_default_override(enabled: bool) -> AgyHeliumDefaultOverride {
    AgyHeliumDefaultOverride {
        prior: AGY_HELIUM_DEFAULT_OVERRIDE.with(|value| value.replace(Some(enabled))),
        _thread: std::marker::PhantomData,
    }
}

impl Drop for AgyHeliumDefaultOverride {
    fn drop(&mut self) {
        AGY_HELIUM_DEFAULT_OVERRIDE.with(|value| value.set(self.prior));
    }
}

/// Thread-scoped switch for current-thread runtime tests of the
/// `opencode_text_progress_batching` flag. Set/unset RPCs update this override instead of
/// racing unrelated tests' process-wide selection.
pub struct OpencodeTextProgressBatchingOverride {
    prior: Option<bool>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

pub fn opencode_text_progress_batching_override(enabled: bool) -> OpencodeTextProgressBatchingOverride {
    OpencodeTextProgressBatchingOverride {
        prior: OPENCODE_TEXT_PROGRESS_BATCHING_OVERRIDE.with(|value| value.replace(Some(enabled))),
        _thread: std::marker::PhantomData,
    }
}

impl Drop for OpencodeTextProgressBatchingOverride {
    fn drop(&mut self) {
        OPENCODE_TEXT_PROGRESS_BATCHING_OVERRIDE.with(|value| value.set(self.prior));
    }
}

/// Overrides Claude's trust store on this thread without changing HOME.
/// Use synchronous work or a current-thread runtime; spawned threads do not
/// inherit this override. The guard cannot move between threads.
pub struct ClaudeConfigOverride {
    prior: Option<std::path::PathBuf>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

pub fn claude_config_override(path: &Path) -> ClaudeConfigOverride {
    let prior = CLAUDE_CONFIG_PATH.with(|slot| slot.replace(Some(path.to_owned())));
    ClaudeConfigOverride {
        prior,
        _thread: std::marker::PhantomData,
    }
}

impl Drop for ClaudeConfigOverride {
    fn drop(&mut self) {
        CLAUDE_CONFIG_PATH.with(|slot| slot.replace(self.prior.take()));
    }
}

/// RAII override of [`crate::codex::CODEX_HOMES_ROOT_ENV`], obtained
/// from [`codex_homes_override`].
///
/// Holds [`crate::codex::CODEX_HOMES_ENV_TEST_LOCK`] for its whole
/// lifetime and restores the prior value of the variable on drop, so
/// two tests in the same binary cannot interleave their overrides.
/// That coupling is the point: the lock and the `set_var` are acquired
/// together by construction, so no call site can set the variable
/// while forgetting the lock.
pub struct CodexHomesOverride {
    /// Dropped last-but-one; releasing it after the restore below is
    /// what makes the whole set/restore pair atomic w.r.t. other tests.
    _lock: std::sync::MutexGuard<'static, ()>,
    prior: Option<std::ffi::OsString>,
}

/// Point per-run `CODEX_HOME` resolution at `root` for as long as the
/// returned guard lives.
///
/// Every test in every crate that needs a disposable homes root goes
/// through here. Because the guard owns a `MutexGuard`, holding it
/// across an `.await` would trip `clippy::await_holding_lock`; tests
/// that need async work under the override drive their own
/// current-thread runtime with `block_on` instead, which keeps the
/// guard inside a single blocking call on a runtime the test owns.
pub fn codex_homes_override(root: &Path) -> CodexHomesOverride {
    let lock = crate::codex::CODEX_HOMES_ENV_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let prior = std::env::var_os(crate::codex::CODEX_HOMES_ROOT_ENV);
    // SAFETY: `lock` is held for the lifetime of the returned guard and
    // is the process-wide gate on this key, so no other thread is
    // reading or writing it concurrently. The prior value is restored
    // in `Drop` before the lock is released.
    unsafe { std::env::set_var(crate::codex::CODEX_HOMES_ROOT_ENV, root) };
    CodexHomesOverride { _lock: lock, prior }
}

impl Drop for CodexHomesOverride {
    fn drop(&mut self) {
        // SAFETY: same as in `codex_homes_override` — the lock this
        // guard owns is still held, and is released only after this
        // body returns.
        match self.prior.as_ref() {
            Some(value) => unsafe { std::env::set_var(crate::codex::CODEX_HOMES_ROOT_ENV, value) },
            None => unsafe { std::env::remove_var(crate::codex::CODEX_HOMES_ROOT_ENV) },
        }
    }
}

/// RAII override of [`crate::grok::GROK_HOMES_ROOT_ENV`], obtained from
/// [`grok_homes_override`]. Mirrors [`CodexHomesOverride`] /
/// [`codex_homes_override`] above — see those docs for the
/// lock-and-set-together rationale.
pub struct GrokHomesOverride {
    _lock: std::sync::MutexGuard<'static, ()>,
    prior: Option<std::ffi::OsString>,
}

/// Point per-run `GROK_HOME` resolution at `root` for as long as the
/// returned guard lives. Mirrors [`codex_homes_override`].
pub fn grok_homes_override(root: &Path) -> GrokHomesOverride {
    let lock = crate::grok::GROK_HOMES_ENV_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let prior = std::env::var_os(crate::grok::GROK_HOMES_ROOT_ENV);
    // SAFETY: `lock` is held for the lifetime of the returned guard and
    // is the process-wide gate on this key, so no other thread is
    // reading or writing it concurrently. The prior value is restored
    // in `Drop` before the lock is released.
    unsafe { std::env::set_var(crate::grok::GROK_HOMES_ROOT_ENV, root) };
    GrokHomesOverride { _lock: lock, prior }
}

/// RAII override of [`crate::transcript_store::WORKER_TRANSCRIPTS_ROOT_ENV`],
/// obtained from [`transcript_store_override`].
///
/// The guard serializes every test that changes the process-wide transcript
/// store root, including tests that temporarily clear it to exercise the
/// production default. Always acquire this guard after any homes override;
/// it is the innermost environment lock.
pub struct TranscriptStoreOverride {
    _lock: std::sync::MutexGuard<'static, ()>,
    prior: Option<std::ffi::OsString>,
}

static TRANSCRIPT_STORE_ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Point durable worker transcript storage at `root` for as long as the
/// returned guard lives. Always call this after acquiring any homes override,
/// so the transcript-store lock remains innermost.
pub fn transcript_store_override(root: &Path) -> TranscriptStoreOverride {
    TranscriptStoreOverride::set(Some(root))
}

impl TranscriptStoreOverride {
    /// Temporarily clear the transcript-store override while retaining the
    /// shared environment lock. This is used to test the production default.
    pub fn unset() -> Self {
        Self::set(None)
    }

    fn set(root: Option<&Path>) -> Self {
        let lock = TRANSCRIPT_STORE_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let prior = std::env::var_os(crate::transcript_store::WORKER_TRANSCRIPTS_ROOT_ENV);
        // SAFETY: the process-wide lock above is held until this guard restores the variable.
        match root {
            Some(root) => unsafe { std::env::set_var(crate::transcript_store::WORKER_TRANSCRIPTS_ROOT_ENV, root) },
            None => unsafe { std::env::remove_var(crate::transcript_store::WORKER_TRANSCRIPTS_ROOT_ENV) },
        }
        Self { _lock: lock, prior }
    }
}

impl Drop for TranscriptStoreOverride {
    fn drop(&mut self) {
        // SAFETY: this guard still holds the process-wide lock.
        match self.prior.as_ref() {
            Some(value) => unsafe { std::env::set_var(crate::transcript_store::WORKER_TRANSCRIPTS_ROOT_ENV, value) },
            None => unsafe { std::env::remove_var(crate::transcript_store::WORKER_TRANSCRIPTS_ROOT_ENV) },
        }
    }
}

impl Drop for GrokHomesOverride {
    fn drop(&mut self) {
        // SAFETY: same as in `grok_homes_override` — the lock this guard
        // owns is still held, and is released only after this body
        // returns.
        match self.prior.as_ref() {
            Some(value) => unsafe { std::env::set_var(crate::grok::GROK_HOMES_ROOT_ENV, value) },
            None => unsafe { std::env::remove_var(crate::grok::GROK_HOMES_ROOT_ENV) },
        }
    }
}

/// RAII override of [`crate::kiro::KIRO_HOMES_ROOT_ENV`].
pub struct KiroHomesOverride {
    _lock: std::sync::MutexGuard<'static, ()>,
    prior: Option<std::ffi::OsString>,
}

/// Point per-run `KIRO_HOME` resolution at `root` for as long as the
/// returned guard lives. Mirrors [`grok_homes_override`].
pub fn kiro_homes_override(root: &Path) -> KiroHomesOverride {
    let lock = crate::kiro::KIRO_HOMES_ENV_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let prior = std::env::var_os(crate::kiro::KIRO_HOMES_ROOT_ENV);
    // SAFETY: `lock` is held for the lifetime of the returned guard.
    unsafe { std::env::set_var(crate::kiro::KIRO_HOMES_ROOT_ENV, root) };
    KiroHomesOverride { _lock: lock, prior }
}

impl Drop for KiroHomesOverride {
    fn drop(&mut self) {
        // SAFETY: same as in `kiro_homes_override` — the lock this guard
        // owns is still held, and is released only after this body returns.
        match self.prior.as_ref() {
            Some(value) => unsafe { std::env::set_var(crate::kiro::KIRO_HOMES_ROOT_ENV, value) },
            None => unsafe { std::env::remove_var(crate::kiro::KIRO_HOMES_ROOT_ENV) },
        }
    }
}

/// RAII override of [`crate::agy::AGY_HOMES_ROOT_ENV`], obtained from
/// [`agy_homes_override`]. Mirrors [`GrokHomesOverride`] — see that type
/// and [`codex_homes_override`] for the lock-and-set-together rationale.
pub struct AgyHomesOverride {
    _lock: std::sync::MutexGuard<'static, ()>,
    prior: Option<std::ffi::OsString>,
}

/// Point per-run `agy` HOME resolution at `root` for as long as the
/// returned guard lives. Mirrors [`grok_homes_override`].
pub fn agy_homes_override(root: &Path) -> AgyHomesOverride {
    let lock = crate::agy::AGY_HOMES_ENV_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let prior = std::env::var_os(crate::agy::AGY_HOMES_ROOT_ENV);
    // SAFETY: `lock` is held for the lifetime of the returned guard and
    // is the process-wide gate on this key, so no other thread is
    // reading or writing it concurrently. The prior value is restored
    // in `Drop` before the lock is released.
    unsafe { std::env::set_var(crate::agy::AGY_HOMES_ROOT_ENV, root) };
    AgyHomesOverride { _lock: lock, prior }
}

impl Drop for AgyHomesOverride {
    fn drop(&mut self) {
        // SAFETY: same as in `agy_homes_override` — the lock this guard
        // owns is still held, and is released only after this body
        // returns.
        match self.prior.as_ref() {
            Some(value) => unsafe { std::env::set_var(crate::agy::AGY_HOMES_ROOT_ENV, value) },
            None => unsafe { std::env::remove_var(crate::agy::AGY_HOMES_ROOT_ENV) },
        }
    }
}

/// RAII override of `HOME`, obtained from [`home_override`].
///
/// Holds [`crate::grok::GROK_HOMES_ENV_TEST_LOCK`] for its whole lifetime
/// and restores the prior value of the variable on drop, so tests that
/// redirect any driver home cannot interleave their process-global changes.
pub struct HomeOverride {
    _lock: std::sync::MutexGuard<'static, ()>,
    prior: Option<std::ffi::OsString>,
}

/// Point `HOME` at `home` for as long as the returned guard lives.
pub fn home_override(home: &Path) -> HomeOverride {
    let lock = crate::grok::GROK_HOMES_ENV_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let prior = std::env::var_os("HOME");
    // SAFETY: `lock` is held for the lifetime of the returned guard and
    // is the process-wide gate on this key, so no other thread is
    // reading or writing it concurrently. The prior value is restored
    // in `Drop` before the lock is released.
    unsafe { std::env::set_var("HOME", home) };
    HomeOverride { _lock: lock, prior }
}

impl Drop for HomeOverride {
    fn drop(&mut self) {
        match self.prior.as_ref() {
            // SAFETY: this override still owns the shared environment lock.
            Some(value) => unsafe { std::env::set_var("HOME", value) },
            // SAFETY: this override still owns the shared environment lock.
            None => unsafe { std::env::remove_var("HOME") },
        }
    }
}

/// RAII override of `SHELL`, obtained from [`shell_override`].
///
/// Holds [`SHELL_ENV_TEST_LOCK`] for its whole lifetime and restores the
/// prior value of the variable on drop, so tests that redirect the login
/// shell cannot interleave their process-global changes — the same
/// lock-and-set-together coupling [`CodexHomesOverride`] documents.
pub struct ShellOverride {
    _lock: std::sync::MutexGuard<'static, ()>,
    prior: Option<std::ffi::OsString>,
}

static SHELL_ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Point `SHELL` at `shell` for as long as the returned guard lives.
pub fn shell_override(shell: &Path) -> ShellOverride {
    let lock = SHELL_ENV_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let prior = std::env::var_os("SHELL");
    // SAFETY: `lock` is held for the lifetime of the returned guard and
    // is the process-wide gate on this key, so no other thread is
    // reading or writing it concurrently. The prior value is restored
    // in `Drop` before the lock is released.
    unsafe { std::env::set_var("SHELL", shell) };
    ShellOverride { _lock: lock, prior }
}

impl Drop for ShellOverride {
    fn drop(&mut self) {
        match self.prior.as_ref() {
            // SAFETY: this override still owns the shared environment lock.
            Some(value) => unsafe { std::env::set_var("SHELL", value) },
            // SAFETY: this override still owns the shared environment lock.
            None => unsafe { std::env::remove_var("SHELL") },
        }
    }
}

/// RAII override of both [`crate::codex::CODEX_HOMES_ROOT_ENV`] and
/// [`crate::driver::codex::CODEX_AUTH_SOURCE_ENV`], obtained from
/// [`codex_auth_source_override`].
///
/// `CODEX_AUTH_SOURCE_ENV` rides on the same
/// [`crate::codex::CODEX_HOMES_ENV_TEST_LOCK`] a bare homes override
/// takes (see that type's doc comment): both env vars gate the same
/// per-run Codex-home resolution, so one lock, taken once, covers both.
/// This type exists so a test that needs to point *both* at a temp tree
/// does it through one call instead of hand-rolling the set/restore pair
/// at each call site.
pub struct CodexAuthSourceOverride {
    auth_prior: Option<std::ffi::OsString>,
    _homes: CodexHomesOverride,
}

/// Point per-run `CODEX_HOME` resolution at `homes_root` and the operator
/// auth snapshot at `auth_source`, both for as long as the returned guard
/// lives. See [`codex_homes_override`] for the locking/async caveats,
/// which apply identically here.
pub fn codex_auth_source_override(homes_root: &Path, auth_source: &Path) -> CodexAuthSourceOverride {
    let homes = codex_homes_override(homes_root);
    let auth_prior = std::env::var_os(crate::codex::CODEX_AUTH_SOURCE_ENV);
    // SAFETY: `homes` holds the process-wide lock covering this key too
    // (see the type doc above) for the lifetime of the returned guard.
    unsafe { std::env::set_var(crate::codex::CODEX_AUTH_SOURCE_ENV, auth_source) };
    CodexAuthSourceOverride {
        auth_prior,
        _homes: homes,
    }
}

impl Drop for CodexAuthSourceOverride {
    fn drop(&mut self) {
        // Runs before the `_homes` field's own `Drop` (struct fields drop
        // in declaration order, but this impl's body runs first), so the
        // auth var is restored while the lock is still held.
        // SAFETY: same as `codex_homes_override` — lock still held.
        match self.auth_prior.take() {
            Some(value) => unsafe { std::env::set_var(crate::codex::CODEX_AUTH_SOURCE_ENV, value) },
            None => unsafe { std::env::remove_var(crate::codex::CODEX_AUTH_SOURCE_ENV) },
        }
    }
}

/// [`CodexAuthSourceOverride`] plus a `PATH` that finds a specific `codex`,
/// obtained from [`codex_auth_source_and_path_override`].
///
/// The hook-trust gate resolves `codex` from `PATH` outside `cfg(test)` of
/// this crate, and Bazel's hermetic test wrapper replaces `PATH` with its own
/// runtime directory, so a cross-crate test that must attest guards against
/// the pinned release has to supply one. `PATH` is restored on drop while the
/// shared homes lock (held by the inner override) is still owned.
///
/// Mutating `PATH` is not synchronized with other threads that read it, and
/// the homes lock only gates `CODEX_HOMES_ROOT` / `CODEX_AUTH_SOURCE`. It may
/// therefore only be used from a process that runs a single test and has not
/// yet spawned other threads that spawn processes or read `PATH`.
pub struct CodexAuthSourcePathOverride {
    path_prior: Option<std::ffi::OsString>,
    _auth: CodexAuthSourceOverride,
}

/// Like [`codex_auth_source_override`], and additionally prepend `codex_bin_dir`
/// (a directory containing an executable named `codex`) to `PATH` for as long
/// as the returned guard lives.
pub fn codex_auth_source_and_path_override(
    homes_root: &Path,
    auth_source: &Path,
    codex_bin_dir: &Path,
) -> CodexAuthSourcePathOverride {
    let auth = codex_auth_source_override(homes_root, auth_source);
    let path_prior = std::env::var_os("PATH");
    let mut dirs = vec![codex_bin_dir.to_path_buf()];
    if let Some(prior) = path_prior.as_ref() {
        dirs.extend(std::env::split_paths(prior));
    }
    let joined = std::env::join_paths(dirs).expect("join PATH entries");
    // SAFETY: the homes lock does NOT guard `PATH`. The precondition (see the
    // type docs) is that the process runs a single test, so no other thread
    // reads or spawns with `PATH` concurrently; `PATH` is restored in `Drop`.
    unsafe { std::env::set_var("PATH", joined) };
    CodexAuthSourcePathOverride {
        path_prior,
        _auth: auth,
    }
}

impl Drop for CodexAuthSourcePathOverride {
    fn drop(&mut self) {
        // SAFETY: same single-test-process precondition as the setter.
        match self.path_prior.take() {
            Some(value) => unsafe { std::env::set_var("PATH", value) },
            None => unsafe { std::env::remove_var("PATH") },
        }
    }
}

/// A minimal [`DriverDescriptor`] to pair with [`StubDriver`]. Its menu
/// resolves everything to one `"stub-model"` slug, which is enough for
/// tests that only exercise capability declaration or the seams a stub
/// stands in for.
pub fn stub_descriptor() -> DriverDescriptor {
    DriverDescriptor {
        name: "stub",
        harness: "stub",
        label: "Stub Driver",
        binary: "stub",
        config_dir: ".stub",
        agent_rules_filename: "AGENTS.md",
        initial_prompt_filename: "initial-prompt.txt",
        model_menu: ModelMenu {
            resolve_model_effort: None,
            work_type_policy: None,
            engine_default: "stub-model",
            effort_value_for_level: |_| None,
            default_model_for_level: |_| "stub-model",
            model_for_reasoning: |_| "stub-model",
            review_model_for_tier: |_| "stub-model",
            design_investigation_model: None,
            investigation_routing: None,
            prompt_addendum_for_level: |_| None,
            model_requires_auto_permissions: |_| false,
            model_belongs_to_driver: |_| true,
        },
    }
}

/// Configurable [`AgentDriver`] stub. Every method beyond
/// `descriptor`/`capabilities` is unimplemented (or a harmless no-op for
/// the methods that can't panic on the hot paths, like
/// `normalize_transcript_entry`) — callers that need this fixture only
/// ever exercise capability declaration and menu resolution against it.
///
/// `post_hoc_interception_fn` defaults to `None` (same as the trait's
/// default); set it with [`StubDriver::with_post_hoc_interception`] to
/// exercise a downstream crate's `AbsenceDisposition::Degrade` dispatch
/// for [`super::Capability::ToolUseInterception`] without a second real
/// driver implementation.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub struct StubDriver {
    pub descriptor: DriverDescriptor,
    pub caps: CapabilitySet,
    pub post_hoc_interception_fn: Option<PostHocInterceptionFn>,
    #[builder(default = ProgressFidelity::Minimal)]
    pub progress_fidelity: ProgressFidelity,
    #[builder(default)]
    pub remote_spawn_host_independent: bool,
    #[builder(default)]
    pub hooks_in_worker_settings: bool,
}

impl StubDriver {
    pub fn new(descriptor: DriverDescriptor, caps: CapabilitySet) -> Self {
        Self {
            descriptor,
            caps,
            post_hoc_interception_fn: None,
            // Minimal: call-site cutover tests that seed live state from a
            // stub don't need a Claude-shaped cadence.
            progress_fidelity: ProgressFidelity::Minimal,
            remote_spawn_host_independent: false,
            hooks_in_worker_settings: false,
        }
    }

    /// Chainable: register the fixture's [`PostHocInterceptionFn`].
    pub fn with_post_hoc_interception(mut self, f: PostHocInterceptionFn) -> Self {
        self.post_hoc_interception_fn = Some(f);
        self
    }

    /// Chainable: override the fixture's declared [`ProgressFidelity`]
    /// (defaults to `Minimal`). Local spawn tests that need to pass the
    /// Rich-progress dispatch gate use `ProgressFidelity::Rich`.
    pub fn with_progress_fidelity(mut self, fidelity: ProgressFidelity) -> Self {
        self.progress_fidelity = fidelity;
        self
    }

    /// Chainable: declare the stub's spawn plan as host-independent so remote
    /// composition can accept it. Defaults to `false`, matching the trait.
    pub fn with_remote_spawn_host_independent(mut self, independent: bool) -> Self {
        self.remote_spawn_host_independent = independent;
        self
    }

    /// Chainable: wire progress hooks into the worker settings file so the
    /// remote observability gate treats the stub like Claude. Defaults to
    /// `false` (`DriverOwned` hook wiring).
    pub fn with_hooks_in_worker_settings(mut self, hooks: bool) -> Self {
        self.hooks_in_worker_settings = hooks;
        self
    }
}

#[async_trait]
impl AgentDriver for StubDriver {
    fn descriptor(&self) -> &DriverDescriptor {
        &self.descriptor
    }
    fn capabilities(&self) -> CapabilitySet {
        self.caps.clone()
    }
    fn post_hoc_interception(&self) -> Option<PostHocInterceptionFn> {
        self.post_hoc_interception_fn
    }
    fn spawn_invocation(&self, request: SpawnRequest<'_>) -> SpawnPlan {
        // Distinctive, non-Claude command line so call-site cutover tests
        // can prove a registered stub (not ClaudeDriver) produced the
        // spawn plan. Uses the descriptor's binary so each stub is
        // recognisable by slug without a custom impl.
        SpawnPlan {
            command: format!("{} --model {}\n", self.descriptor.binary, request.model),
            env: vec![],
        }
    }
    async fn provision_workspace(&self, _: &Path, _: &str, _: &str) -> anyhow::Result<Option<DriverRuntimeState>> {
        unimplemented!()
    }
    async fn teardown_workspace(
        &self,
        _: Option<&Path>,
        _: &str,
        _: Option<&DriverRuntimeState>,
    ) -> anyhow::Result<()> {
        unimplemented!()
    }
    async fn write_permission_config(&self, _: &PermissionInput, _: &Path) -> anyhow::Result<PermissionArtifacts> {
        unimplemented!()
    }
    fn progress_fidelity(&self) -> ProgressFidelity {
        self.progress_fidelity
    }
    fn progress_ingress_kind(&self) -> crate::ProgressIngressKind {
        ProgressIngressKind::HookCallback
    }
    fn progress_observation_wiring(&self, _: &ProgressObservationConfig) -> ProgressIngress {
        let destination = if self.hooks_in_worker_settings {
            HookWiringDestination::WorkerSettingsFile
        } else {
            HookWiringDestination::DriverOwned
        };
        ProgressIngress::HookCallback(ProgressObservationWiring {
            hooks: serde_json::Map::new(),
            destination,
        })
    }
    fn remote_spawn_host_independent(&self) -> bool {
        self.remote_spawn_host_independent
    }
    fn normalize_progress_event(&self, _: &serde_json::Value) -> Result<WorkerEvent, NormalizeError> {
        unimplemented!()
    }
    fn turn_boundary(&self, _: &WorkerEvent) -> Option<TurnEnd> {
        // Declares no turn boundary. Like `transcript_path_for_session`
        // this sits on an ingress hot path, so it answers instead of
        // panicking — and "this driver has no boundary to report" is the
        // answer a stub can honestly give.
        None
    }
    fn tool_use_interception_wiring(&self, _: &ToolUseInterceptionConfig) -> ToolUseInterceptionWiring {
        ToolUseInterceptionWiring {
            pre_tool_use_hooks: Vec::new(),
        }
    }
    fn agent_rules_preamble(&self, _checkleft_pinned: bool) -> String {
        // Distinctive marker so write_workspace_files tests can prove
        // the rendered agent-rules file came from this stub, not Claude.
        "# stub-driver preamble\n".to_owned()
    }
    fn transcript_path_for_session(&self, _: &serde_json::Value) -> Option<String> {
        None
    }
    fn normalize_transcript_entry(&self, raw: serde_json::Value) -> serde_json::Value {
        raw
    }
    fn extract_error_from_transcript(&self, _: &[serde_json::Value]) -> Option<String> {
        None
    }
    fn classify_error(&self, _: &str) -> WorkerErrorClass {
        unimplemented!()
    }
    fn structured_output_fallback(&self, _: StructuredOutputKind, _: &str) -> Vec<FallbackCandidate> {
        Vec::new()
    }
}

/// Test driver that delegates all Antigravity-harness behaviour to
/// [`crate::AgyDriver`] while presenting a distinct routable slug (`name`).
///
/// Lets registry-driven tests assert that every Antigravity-harness-keyed
/// consumer resolves by [`DriverDescriptor::harness`] rather than matching the
/// literal `"agy"` slug.
pub struct AgyHarnessAliasDriver {
    descriptor: DriverDescriptor,
    inner: crate::AgyDriver,
}

impl AgyHarnessAliasDriver {
    pub fn new(slug: &'static str) -> Self {
        let inner = crate::AgyDriver::default();
        let mut descriptor = inner.descriptor().clone();
        descriptor.name = slug;
        descriptor.label = slug;
        Self { descriptor, inner }
    }
}

#[async_trait]
impl AgentDriver for AgyHarnessAliasDriver {
    fn descriptor(&self) -> &DriverDescriptor {
        &self.descriptor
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
    fn progress_ingress_kind(&self) -> ProgressIngressKind {
        self.inner.progress_ingress_kind()
    }
    fn progress_observation_wiring(&self, config: &ProgressObservationConfig) -> ProgressIngress {
        self.inner.progress_observation_wiring(config)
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
    fn transcript_session(&self) -> Option<Box<dyn crate::TranscriptSessionNormalizer>> {
        self.inner.transcript_session()
    }
    fn transcript_containment_root(&self, run_id: &str) -> anyhow::Result<Option<std::path::PathBuf>> {
        self.inner.transcript_containment_root(run_id)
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
    fn worker_process_lifetime(&self) -> WorkerProcessLifetime {
        self.inner.worker_process_lifetime()
    }
}

/// Relative path from `from_dir` to `to`, using `..` components as needed.
/// Used by scratch-link guard tests in the adapter and the data-dir gate.
#[cfg(test)]
pub(crate) fn relative_from(from_dir: &Path, to: &Path) -> std::path::PathBuf {
    let from = std::fs::canonicalize(from_dir).unwrap();
    let to = if to.exists() {
        std::fs::canonicalize(to).unwrap()
    } else {
        to.to_path_buf()
    };
    let mut cursor = from.as_path();
    let mut up = std::path::PathBuf::new();
    loop {
        if to.starts_with(cursor) {
            return up.join(to.strip_prefix(cursor).unwrap());
        }
        match cursor.parent() {
            Some(parent) => {
                up.push("..");
                cursor = parent;
            }
            None => return up.join(&to),
        }
    }
}
