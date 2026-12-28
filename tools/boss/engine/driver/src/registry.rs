//! Registry of named agent drivers for capability-gate lookup at dispatch.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

static BEDROCK_OPENCODE_ACP_ENABLED: AtomicBool = AtomicBool::new(true);
static AGY_HELIUM_DEFAULT_ENABLED: AtomicBool = AtomicBool::new(true);

pub fn bedrock_opencode_acp_enabled() -> bool {
    crate::test_support::BEDROCK_OPENCODE_OVERRIDE
        .with(|value| value.get())
        .unwrap_or_else(|| BEDROCK_OPENCODE_ACP_ENABLED.load(Ordering::Acquire))
}

/// Mirror the live engine flag. Existing launch Arcs and recorded harnesses
/// remain stable when subsequent lookups select the other implementation.
pub fn set_bedrock_opencode_acp_enabled(enabled: bool) {
    let scoped = crate::test_support::BEDROCK_OPENCODE_OVERRIDE.with(|value| {
        if value.get().is_some() {
            value.set(Some(enabled));
            true
        } else {
            false
        }
    });
    if !scoped {
        BEDROCK_OPENCODE_ACP_ENABLED.store(enabled, Ordering::Release);
    }
}

/// Whether Antigravity (`agy`) uses Gemini Helium for light, standard, and
/// review tiers (mirroring the `agy_helium_default` feature flag). When `false`,
/// Antigravity reverts to the legacy Hydrogen (light) + Neon (standard/review) split.
pub fn agy_helium_default_enabled() -> bool {
    crate::test_support::AGY_HELIUM_DEFAULT_OVERRIDE
        .with(|value| value.get())
        .unwrap_or_else(|| AGY_HELIUM_DEFAULT_ENABLED.load(Ordering::Acquire))
}

/// Family an unstarted agy review member should launch with under the live
/// `agy_helium_default` descriptor. Supervisors already re-resolve through
/// their role path and return `None` here. Ordinary members use the review
/// tier (Helium, or Neon when the flag is off). The Small default (Helium,
/// or Hydrogen when the flag is off) is only the light-fallback slot:
/// `AgyReviewer` in a single-reviewer batch. A member recovery moved onto
/// agy keeps the review tier even in a solo batch. Effort, driver assignment,
/// and in-flight runs are out of scope.
pub fn live_agy_review_member_model(
    requested_driver: &str,
    role: boss_protocol::ReviewBatchMemberRole,
    single_reviewer: bool,
) -> Option<&'static str> {
    if requested_driver != boss_protocol::DRIVER_SLUG_AGY || role == boss_protocol::ReviewBatchMemberRole::Supervisor {
        return None;
    }
    let registry = DriverRegistry::default();
    let menu = &registry.get("agy").expect("agy registered").descriptor().model_menu;
    Some(
        if role == boss_protocol::ReviewBatchMemberRole::AgyReviewer && single_reviewer {
            (menu.default_model_for_level)(boss_protocol::EffortLevel::Small)
        } else {
            (menu.review_model_for_tier)(boss_protocol::ReviewModelTier::Balanced)
        },
    )
}

/// Mirror the live `agy_helium_default` engine feature flag.
pub fn set_agy_helium_default_enabled(enabled: bool) {
    let scoped = crate::test_support::AGY_HELIUM_DEFAULT_OVERRIDE.with(|value| {
        if value.get().is_some() {
            value.set(Some(enabled));
            true
        } else {
            false
        }
    });
    if !scoped {
        AGY_HELIUM_DEFAULT_ENABLED.store(enabled, Ordering::Release);
    }
}

use super::{
    AgentDriver, AgyDriver, CapabilityResolver, ClaudeDriver, CodexDriver, GrokDriver, KiroDriver, ProgressIngressKind,
    WorkerProcessLifetime,
};

/// A driver slug the current binary's [`DriverRegistry`] does not recognise.
///
/// Returned by [`DriverRegistry::require`] rather than panicking: slugs are
/// validated at write time, but a version skew or stale DB row can still
/// produce a value not present in this binary's registry. Call sites treat
/// this as a dispatch / spawn error so the work item fails closed instead of
/// silently falling through to Claude.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownDriverSlug(pub String);

impl fmt::Display for UnknownDriverSlug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "driver '{}' is not registered", self.0)
    }
}

impl std::error::Error for UnknownDriverSlug {}

/// Registry of built-in agent drivers, keyed by driver slug.
///
/// The engine constructs a `DriverRegistry` at dispatch time to resolve a
/// driver slug (e.g. `"claude"`) to its [`AgentDriver`] instance, then
/// builds a [`CapabilityResolver`] to run the dispatch-gate check — and
/// every consuming call site (spawn, provision, settings wiring, progress
/// normalise) looks the same slug up again rather than constructing a
/// concrete driver type.
///
/// The default registry contains all built-in drivers. Future drivers
/// (e.g. `CopilotDriver`) register themselves here when added via
/// [`Self::with_driver`] or by extending [`Default`].
pub struct DriverRegistry {
    drivers: HashMap<&'static str, Arc<dyn AgentDriver>>,
    /// Retained implementations for recorded launches, keyed by slug and harness.
    /// These never make a slug eligible for dispatch on their own.
    alternate_harnesses: HashMap<&'static str, HashMap<&'static str, Arc<dyn AgentDriver>>>,
    /// Drivers known to this binary for guard/integrity/dialog checks on existing
    /// or isolated executions, but not yet dispatchable (0% production traffic).
    /// Entries here are intentionally excluded from `get`, `require`, `slugs`,
    /// and dispatch eligibility, and must be removed once registered in `drivers`.
    guard_only_drivers: HashMap<&'static str, Arc<dyn AgentDriver>>,
    /// Optional per-registry `bedrock_opencode_acp` override so isolated tests
    /// and explicit flag-flip probes never depend on or mutate the process-wide
    /// atomic switch.
    bedrock_opencode_acp: Option<bool>,
}

impl Default for DriverRegistry {
    fn default() -> Self {
        let mut drivers: HashMap<&'static str, Arc<dyn AgentDriver>> = HashMap::new();
        drivers.insert("claude", Arc::new(ClaudeDriver));
        drivers.insert("codex", Arc::new(CodexDriver::default()));
        drivers.insert(
            "openrouter",
            Arc::new(crate::OpencodeBedrockDriver::for_profile(
                &crate::opencode::OPENROUTER_PROFILE,
            )),
        );
        drivers.insert("bedrock", Arc::new(crate::OpencodeBedrockDriver::default()));
        drivers.insert("grok", Arc::new(GrokDriver::default()));
        drivers.insert("agy", Arc::new(AgyDriver::default()));
        drivers.insert(
            "agy-3p",
            Arc::new(AgyDriver::new(crate::agy::AgyQuotaGroup::ThirdParty)),
        );
        drivers.insert("kiro", Arc::new(KiroDriver::default()));
        let guard_only_drivers: HashMap<&'static str, Arc<dyn AgentDriver>> = HashMap::new();
        for (slug, driver) in &drivers {
            assert!(
                !guard_only_drivers.contains_key(slug),
                "driver '{slug}' is registered in both `drivers` and `guard_only_drivers`; remove the guard-only entry"
            );
            refuse_empty_harness(slug, driver.as_ref());
            refuse_stdout_jsonl_ingress(slug, driver.as_ref());
            refuse_one_turn_per_process(slug, driver.as_ref());
            refuse_inconsistent_interrupt_declaration(slug, driver.as_ref());
        }
        Self {
            drivers,
            alternate_harnesses: HashMap::new(),
            guard_only_drivers,
            bedrock_opencode_acp: None,
        }
        .with_alternate_harness("bedrock", Arc::new(CodexDriver::new(crate::CodexProvider::Bedrock)))
    }
}

fn refuse_empty_harness(slug: &str, driver: &dyn AgentDriver) {
    assert!(
        !driver.descriptor().harness.is_empty(),
        "driver '{slug}' declared an empty harness in its DriverDescriptor; every registered \
         driver must declare the CLI harness it runs on",
    );
}

/// Registration-time guard for the discontinued engine-spawned
/// stdout-JSONL topology: `codex-as-a-first-class-agent-driver.md` recorded,
/// then reversed, a plan to keep `ProgressIngress::StdoutJsonl` for an
/// engine-owns-the-pipe Codex topology. That topology was never pursued, and
/// production ingress activation (`ServerState::prepare_progress_ingress`)
/// only wires up `AgentJsonlFile` — a built-in driver that declared
/// `StdoutJsonl` would register successfully but its run would silently
/// stall in `Spawning` forever, since nothing would ever read the stream it
/// named. Panicking here at registration turns that into a loud failure at
/// startup instead of a silent hang discovered only via the staleness sweep.
///
/// Deliberately probes only the built-in slugs constructed above, not
/// [`DriverRegistry::with_driver`] generally: the shared JSONL reader crate
/// (`boss-engine-stdout-progress`) legitimately registers synthetic
/// `StdoutJsonl`-declaring test drivers to exercise that still-supported
/// generic ingress kind in isolation from any real driver.
fn refuse_stdout_jsonl_ingress(slug: &str, driver: &dyn AgentDriver) {
    assert!(
        driver.progress_ingress_kind() != ProgressIngressKind::StdoutJsonl,
        "driver '{slug}' declared ProgressIngress::StdoutJsonl at registration; the engine-spawned \
         stdout-JSONL topology was intentionally discontinued and production ingress activation does \
         not wire it up — see tools/boss/docs/designs/codex-as-a-first-class-agent-driver.md"
    );
}

/// Registration-time guard for [`WorkerProcessLifetime::OneTurnPerProcess`]:
/// the classification/drain machinery that let the engine's process-liveness
/// reapers tell a one-turn-per-process driver's expected exit apart from a
/// death was removed once Codex (the last driver that declared it) moved to
/// a persistent interactive session — see
/// `docs/investigations/codex-tui-pivot-pricing-2026-07-30.md`. A driver that
/// declares this variant today would silently get the *old*, wrong
/// treatment back (every exit read as a death, mid-turn or not) with nothing
/// to catch the contradiction, which is exactly the misclassification that
/// machinery existed to prevent. Panicking here at registration turns a
/// driver author's untested assumption into a loud startup failure instead
/// of a redispatch storm discovered in production.
///
/// Deliberately probes only the built-in slugs constructed above, not
/// [`DriverRegistry::with_driver`] generally, mirroring
/// [`refuse_stdout_jsonl_ingress`].
fn refuse_one_turn_per_process(slug: &str, driver: &dyn AgentDriver) {
    assert!(
        driver.worker_process_lifetime() != WorkerProcessLifetime::OneTurnPerProcess,
        "driver '{slug}' declared WorkerProcessLifetime::OneTurnPerProcess at registration; the \
         classification/drain machinery that distinguished a one-shot driver's expected exit from \
         a death was removed once no driver needed it any more — rebuild that machinery before a \
         driver can declare this lifetime — see \
         tools/boss/docs/investigations/codex-tui-pivot-pricing-2026-07-30.md"
    );
}

/// Registration-time guard that a driver's two interrupt answers agree.
///
/// [`AgentDriver::interrupt`] names the *transport* and
/// [`AgentDriver::interrupt_plan`] the *timing and evidence*; both also
/// encode "this driver cannot be interrupted" (as
/// [`crate::InterruptDelivery::Unsupported`] and `None` respectively).
/// Nothing in the type system stops one from saying yes while the other says
/// no, and either mismatch is silently wrong in a way an operator would only
/// notice as a probe that never lands:
///
/// * transport without a plan — the interrupting probe path finds no plan and
///   reports the driver as non-interruptible, contradicting a
///   `bossctl agents interrupt` that works; and
/// * a plan without a transport — the plan is dead code that reads as proof
///   the driver was measured.
///
/// A driver declaring [`crate::TurnEndEvidence::RecoveryObserver`] must
/// additionally return `Some` from
/// [`AgentDriver::prepare_interrupt_recovery`] for at least the shape of the
/// contract to hold: that evidence *is* the recovery observer, so without one
/// there is no path from the keystroke to an observable turn end and every
/// interrupt would burn its full attempt budget before failing. (The probe
/// here passes a synthetic run id, so a driver whose per-run state simply
/// does not exist yet legitimately answers `None`; that is why this checks
/// the declaration pair rather than the probe's result.)
///
/// Deliberately probes only the built-in slugs constructed above, mirroring
/// [`refuse_stdout_jsonl_ingress`] and [`refuse_one_turn_per_process`].
pub(crate) fn refuse_inconsistent_interrupt_declaration(slug: &str, driver: &dyn AgentDriver) {
    let transport = driver.interrupt();
    let plan = driver.interrupt_plan();
    assert_eq!(
        transport != crate::InterruptDelivery::Unsupported,
        plan.is_some(),
        "driver '{slug}' disagrees with itself about interrupts: interrupt() = {transport:?} but \
         interrupt_plan() = {plan:?}. A driver that names an interrupt transport must supply the \
         plan that drives it, and one that declares itself uninterruptible must supply neither."
    );
    if let Some(plan) = plan {
        assert!(
            plan.max_attempts >= 1,
            "driver '{slug}' declared an interrupt plan with zero attempts; the interrupt would \
             always report failure without ever being tried"
        );
        assert!(
            !plan.confirm_window.is_zero(),
            "driver '{slug}' declared a zero confirm window; interrupt confirmation must wait \
             for real turn-end evidence"
        );
        match transport {
            crate::InterruptDelivery::PaneEsc => {
                let gesture = plan.gesture.unwrap_or_else(|| {
                    panic!(
                        "driver '{slug}' declares a pane-keystroke interrupt but carries no gesture; \
                         a non-keystroke plan must use a transport the engine can execute"
                    )
                });
                assert!(
                    gesture.presses >= 1,
                    "driver '{slug}' declared an interrupt plan with zero presses; an attempt that \
                     sends nothing can never take"
                );
                assert!(
                    !gesture.key.is_empty(),
                    "driver '{slug}' declared an interrupt plan with an empty key"
                );
            }
            crate::InterruptDelivery::AcpCancel => {
                assert!(
                    plan.gesture.is_none(),
                    "driver '{slug}' declares an ACP-cancel interrupt but carries a terminal \
                     keystroke; ACP cancellation is a protocol call and must not also type into the \
                     worker"
                );
                assert_eq!(
                    plan.turn_end_evidence,
                    crate::TurnEndEvidence::TurnBoundarySignal,
                    "driver '{slug}' must confirm ACP cancellation from the cancelled \
                     session/prompt turn boundary"
                );
            }
            crate::InterruptDelivery::Unsupported => unreachable!("plan presence was checked above"),
        }
    }
}

impl DriverRegistry {
    /// Apply the current credit policy to both Antigravity quota groups.
    pub fn with_agy_credit_preference(self, enabled: bool) -> Self {
        self.with_driver("agy", Arc::new(AgyDriver::default().with_credit_preference(enabled)))
            .with_driver(
                "agy-3p",
                Arc::new(AgyDriver::new(crate::agy::AgyQuotaGroup::ThirdParty).with_credit_preference(enabled)),
            )
    }

    /// Process-wide default registry, built once on first use.
    ///
    /// Per-event call sites (hook handling, transcript lookup) use this
    /// instead of rebuilding [`Self::default`] and re-running its
    /// registration guards on every call. Callers that need to extend the
    /// registry with [`Self::with_driver`] still build their own.
    pub fn shared() -> &'static DriverRegistry {
        static SHARED: std::sync::OnceLock<DriverRegistry> = std::sync::OnceLock::new();
        SHARED.get_or_init(DriverRegistry::default)
    }

    /// Register (or replace) the driver for `slug`. Chainable.
    ///
    /// Lets a caller extend the default registry — e.g. tests that need a
    /// second driver to exercise per-slug menu resolution without a second
    /// real driver implementation.
    pub fn with_driver(mut self, slug: &'static str, driver: Arc<dyn AgentDriver>) -> Self {
        if let Some(previous) = self.drivers.insert(slug, driver) {
            self.alternate_harnesses
                .entry(slug)
                .or_default()
                .insert(previous.descriptor().harness, previous);
        }
        self
    }

    /// Retain another harness for existing runs without changing launch selection.
    /// Production alternates must satisfy the same invariants as built-in drivers.
    pub fn with_alternate_harness(mut self, slug: &'static str, driver: Arc<dyn AgentDriver>) -> Self {
        refuse_empty_harness(slug, driver.as_ref());
        refuse_stdout_jsonl_ingress(slug, driver.as_ref());
        refuse_one_turn_per_process(slug, driver.as_ref());
        refuse_inconsistent_interrupt_declaration(slug, driver.as_ref());
        self.alternate_harnesses
            .entry(slug)
            .or_default()
            .insert(driver.descriptor().harness, driver);
        self
    }

    /// Read launch identity, including Codex state written before harness stamps.
    pub fn harness_from_runtime_state(state: &crate::DriverRuntimeState) -> Option<&str> {
        let value = state.as_value();
        value
            .get("harness")
            .and_then(serde_json::Value::as_str)
            .or_else(|| value.get("codex_home").map(|_| crate::HARNESS_CODEX))
    }

    /// Resolve the recorded harness, never substituting a different active harness.
    pub fn require_for_harness(&self, slug: &str, harness: &str) -> Result<Arc<dyn AgentDriver>, UnknownDriverSlug> {
        self.drivers
            .get(slug)
            .or_else(|| self.guard_only_drivers.get(slug))
            .filter(|driver| driver.descriptor().uses_harness(harness))
            .or_else(|| self.alternate_harnesses.get(slug)?.get(harness))
            .cloned()
            .ok_or_else(|| UnknownDriverSlug(format!("{slug} (harness {harness})")))
    }

    /// Resolve an existing run through its launch state. Only unstamped legacy
    /// state falls back to the active (or guard-only) implementation.
    pub fn require_for_runtime_state(
        &self,
        slug: &str,
        runtime_state: Option<&crate::DriverRuntimeState>,
    ) -> Result<Arc<dyn AgentDriver>, UnknownDriverSlug> {
        match runtime_state.and_then(Self::harness_from_runtime_state) {
            Some(harness) => self.require_for_harness(slug, harness),
            None => self.require_for_transcript(slug),
        }
    }

    /// Pin this registry's active `"bedrock"` harness selection (`true` for
    /// OpenCode ACP, `false` for Codex fallback) without consulting or mutating
    /// the process-wide switch.
    pub fn with_bedrock_opencode_acp(mut self, enabled: bool) -> Self {
        self.bedrock_opencode_acp = Some(enabled);
        self
    }

    /// Return the driver for `slug`, or `None` if the slug is unrecognised.
    pub fn get(&self, slug: &str) -> Option<&Arc<dyn AgentDriver>> {
        let driver = self.drivers.get(slug)?;
        let opencode_enabled = self.bedrock_opencode_acp.unwrap_or_else(bedrock_opencode_acp_enabled);
        if slug == boss_protocol::DRIVER_SLUG_BEDROCK
            && driver.descriptor().uses_harness(crate::HARNESS_OPENCODE)
            && !opencode_enabled
        {
            return self.alternate_harnesses.get(slug)?.get(crate::HARNESS_CODEX);
        }
        Some(driver)
    }

    /// Return the driver for `slug` for guard, integrity-recheck, or
    /// blocking-dialog inspection, including known-but-undispatchable drivers
    /// kept at 0% dispatch traffic.
    pub fn get_for_guard(&self, slug: &str) -> Option<&Arc<dyn AgentDriver>> {
        self.get(slug).or_else(|| self.guard_only_drivers.get(slug))
    }

    /// Resolve a dispatchable or guard-only driver, failing for unknown slugs.
    pub fn require_for_guard(&self, slug: &str) -> Result<&Arc<dyn AgentDriver>, UnknownDriverSlug> {
        self.get_for_guard(slug)
            .ok_or_else(|| UnknownDriverSlug(slug.to_owned()))
    }

    /// Resolve a driver for transcript parsing and existing-run pane operations,
    /// including known-but-undispatchable (guard-only) drivers.
    ///
    /// Retained-transcript parsing, `TailRunTranscript`, and existing-run
    /// interrupt, pane-monitor, delivery, teardown, and recovery use this so a
    /// recorded launch keeps its driver. [`Self::require`] stays dispatch-only
    /// so a guard-only slug cannot be spawned.
    pub fn require_for_transcript(&self, slug: &str) -> Result<Arc<dyn AgentDriver>, UnknownDriverSlug> {
        // The Bedrock primary parser recognizes both ACP and old Codex rollouts,
        // including standalone bossctl readers with no engine flag synchronization.
        self.drivers
            .get(slug)
            .or_else(|| self.guard_only_drivers.get(slug))
            .cloned()
            .ok_or_else(|| UnknownDriverSlug(slug.to_owned()))
    }

    /// Every registered slug, in unspecified order.
    ///
    /// Exists so a behaviour that must hold for *all* drivers can be asserted
    /// against the registry itself rather than a hand-listed set that silently
    /// stops covering the newest driver the moment one is added — the shape of
    /// bug that let Stop-boundary marker handling be Claude-only in practice
    /// while reading as driver-agnostic.
    pub fn slugs(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.drivers.keys().copied()
    }

    /// Select only a native owner for an unpinned model override. Hosted
    /// alternatives remain reachable through traffic allocation or a driver pin.
    pub fn native_owner_for_model(&self, model: &str) -> Option<&'static str> {
        self.slugs()
            .filter(|slug| self.get(slug).is_some_and(|driver| driver.natively_owns_model(model)))
            .min()
    }

    /// Every registered slug whose [`crate::DriverDescriptor::harness`] equals
    /// `harness`, in deterministic sorted order.
    pub fn slugs_for_harness(&self, harness: &str) -> Vec<&'static str> {
        let mut slugs: Vec<&'static str> = self
            .slugs()
            .filter(|slug| {
                self.get(slug)
                    .is_some_and(|driver| driver.descriptor().uses_harness(harness))
            })
            .collect();
        slugs.sort_unstable();
        slugs
    }

    /// Clone of the registered driver for `slug`, or [`UnknownDriverSlug`]
    /// when the slug is unrecognised.
    ///
    /// This is the single mechanism every engine call site should use to
    /// turn a resolved driver slug into an [`AgentDriver`] to invoke. Do
    /// not `match` on the slug or construct a concrete driver type at the
    /// call site — that reintroduces the coupling the registry exists to
    /// remove.
    pub fn require(&self, slug: &str) -> Result<Arc<dyn AgentDriver>, UnknownDriverSlug> {
        self.get(slug)
            .cloned()
            .ok_or_else(|| UnknownDriverSlug(slug.to_owned()))
    }

    /// The subset of `candidates` that can actually run a work item of
    /// `kind` (and, when known, `execution_kind`), in the order `candidates`
    /// gave them.
    ///
    /// Eligibility is not a list this crate maintains — it is
    /// [`CapabilityResolver::check_dispatch`], the same gate
    /// `runner::worker_spawn` runs immediately before a pane spawns, which
    /// resolves the kind's [`crate::KindRequirements`] against each driver's
    /// declared [`crate::CapabilitySet`]. Asking it here is what lets a
    /// scheduling decision made well before dispatch (traffic allocation)
    /// agree with the gate by construction instead of by a parallel copy of
    /// the rules that can drift from it. `execution_kind` is threaded through
    /// unchanged so an escalation `TaskKind` alone cannot express (e.g.
    /// conflict resolution / CI remediation needing
    /// `Capability::CommandOutcomeObservation`) is honoured here exactly as
    /// it is at spawn.
    ///
    /// A slug this registry does not recognise is **not** eligible: an
    /// unknown driver fails closed, exactly as [`Self::require`] does.
    pub fn eligible_drivers_for_kind(
        &self,
        kind: &boss_protocol::TaskKind,
        execution_kind: Option<&boss_protocol::ExecutionKind>,
        candidates: &[&'static str],
    ) -> Vec<&'static str> {
        candidates
            .iter()
            .copied()
            .filter(|slug| {
                self.resolver(slug)
                    .is_some_and(|resolver| resolver.check_dispatch(kind, execution_kind).is_ok())
            })
            .collect()
    }

    /// Build a [`CapabilityResolver`] for the named driver.
    ///
    /// Returns `None` when `slug` is not registered.  An unrecognised slug
    /// should be treated as a dispatch error by the caller: slugs are
    /// validated at write time, but a version skew or stale DB row could
    /// produce a value not present in the current binary's registry.
    pub fn resolver<'a>(&'a self, slug: &str) -> Option<CapabilityResolver<'a>> {
        self.get(slug).map(|driver| CapabilityResolver::new(driver.as_ref()))
    }
}

#[cfg(test)]
#[path = "registry_harness_tests.rs"]
mod harness_tests;

#[cfg(test)]
mod tests {
    // Scoped-home fixtures temporarily clear TEST_TMPDIR. Registry construction
    // resolves transcript storage, so preserve the wrapper root while it reads.
    fn default_registry() -> DriverRegistry {
        let _home = crate::scoped_home::SCOPED_HOME_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        DriverRegistry::default()
    }
    use super::*;
    use crate::test_support::{StubDriver, stub_descriptor};
    use crate::{Capability, CapabilitySet, SpawnRequest};

    #[test]
    fn hosted_models_do_not_claim_native_ownership() {
        let registry = default_registry();
        let hosted = registry.require("agy-3p").unwrap();
        for model in ["opus", "sonnet", "claude-opus-5-5-high", "claude-sonnet-5-5-low"] {
            assert!(hosted.descriptor().model_menu.accepts_model(model));
            assert!(!hosted.natively_owns_model(model));
            assert_eq!(registry.native_owner_for_model(model), Some("claude"));
        }
        assert_eq!(registry.native_owner_for_model("gpt-6-astra"), Some("codex"));
        assert_eq!(registry.native_owner_for_model("gemini-helium"), Some("agy"));
        assert_eq!(registry.native_owner_for_model("gemini-helium-high"), Some("agy"));
        assert_eq!(registry.native_owner_for_model("gemini-4-neon"), Some("agy"));
        assert_eq!(registry.native_owner_for_model("unknown-model"), None);
    }

    /// `progress_ingress_kind` must match the variant the wiring returns for
    /// a real config, since callers classify drivers with it instead of
    /// building the wiring.
    #[test]
    fn ingress_kind_agrees_with_wiring_for_every_builtin_driver() {
        let root = tempfile::tempdir().unwrap();
        let homes = root.path().join("kiro-homes");
        let _env = crate::agy::test_environment::EnvGuard::set(&[(
            crate::kiro::home::KIRO_HOMES_ROOT_ENV,
            homes.to_str().unwrap(),
        )])
        .with_transcript_store(&root.path().join("transcripts"));
        let reg = DriverRegistry::default();
        let tmp = root.path();
        let kiro_home = crate::kiro::kiro_home_for_run("run-kiro").unwrap();
        std::fs::create_dir_all(&kiro_home).unwrap();
        crate::transcript_store::provision_durable_sessions(&kiro_home, "kiro", "run-kiro").unwrap();
        for slug in reg.slugs() {
            let driver = reg.require(slug).unwrap();
            let config = crate::ProgressObservationConfig {
                events_socket_path: tmp.join("events.sock"),
                lease_id: "lease".into(),
                run_id: format!("run-{slug}"),
                workspace_path: tmp.join("ws"),
                forwarder_binary: tmp.join("boss-event"),
            };
            assert_eq!(
                driver.progress_ingress_kind(),
                driver.progress_observation_wiring(&config).kind(),
                "driver '{slug}'"
            );
        }
    }

    /// Minimal subscriber that records whether any ERROR event fired.
    struct ErrorCapture(Arc<std::sync::atomic::AtomicBool>);

    impl tracing::Subscriber for ErrorCapture {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() == tracing::Level::ERROR {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// Building the registry must not probe drivers with a placeholder
    /// config: agy's wiring logs an ERROR for a config it cannot honour.
    #[test]
    fn building_registry_logs_no_error() {
        let saw_error = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let subscriber = ErrorCapture(saw_error.clone());
        tracing::subscriber::with_default(subscriber, || {
            let _ = DriverRegistry::default();
        });
        assert!(
            !saw_error.load(std::sync::atomic::Ordering::SeqCst),
            "DriverRegistry::default() emitted an ERROR-level event"
        );
    }

    #[test]
    fn default_registry_contains_claude() {
        let reg = default_registry();
        assert!(reg.get("claude").is_some(), "default registry must contain 'claude'");
    }

    #[test]
    fn default_registry_contains_codex() {
        let reg = default_registry();
        let driver = reg.require("codex").expect("default registry must contain 'codex'");
        assert_eq!(driver.descriptor().name, "codex");
        assert_eq!(driver.descriptor().config_dir, ".codex");
        assert_eq!(driver.descriptor().agent_rules_filename, "AGENTS.md");
    }

    #[test]
    fn default_registry_contains_grok() {
        let reg = default_registry();
        let driver = reg.require("grok").expect("default registry must contain 'grok'");
        assert_eq!(driver.descriptor().name, "grok");
        assert_eq!(driver.descriptor().config_dir, ".grok");
        assert_eq!(driver.descriptor().agent_rules_filename, "AGENTS.md");
        assert_eq!(driver.descriptor().binary, "grok");
        assert_eq!(driver.descriptor().model_menu.engine_default, "grok-4.6");
    }

    #[test]
    fn default_registry_contains_agy() {
        let reg = default_registry();
        let driver = reg.require("agy").expect("default registry must contain 'agy'");
        assert_eq!(driver.descriptor().name, "agy");
        assert_eq!(driver.descriptor().config_dir, ".agy");
        assert_eq!(driver.descriptor().agent_rules_filename, "AGENTS.md");
        assert_eq!(driver.descriptor().binary, "agy");
        assert_eq!(driver.descriptor().label, "Antigravity");
        assert_eq!(driver.descriptor().model_menu.engine_default, "gemini-helium");
        let _legacy = crate::test_support::agy_helium_default_override(false);
        assert_eq!(driver.descriptor().model_menu.engine_default, "gemini-4-neon");
    }

    #[test]
    fn live_agy_review_member_model_follows_the_helium_flag() {
        use boss_protocol::ReviewBatchMemberRole::{AgyReviewer, ClaudeReviewer, Supervisor};
        assert_eq!(
            super::live_agy_review_member_model("agy", AgyReviewer, false),
            Some("gemini-helium")
        );
        assert_eq!(
            super::live_agy_review_member_model("agy", AgyReviewer, true),
            Some("gemini-helium")
        );
        assert_eq!(
            super::live_agy_review_member_model("agy", ClaudeReviewer, true),
            Some("gemini-helium")
        );
        assert_eq!(super::live_agy_review_member_model("agy", Supervisor, false), None);
        assert_eq!(super::live_agy_review_member_model("claude", AgyReviewer, false), None);
        let _legacy = crate::test_support::agy_helium_default_override(false);
        assert_eq!(
            super::live_agy_review_member_model("agy", AgyReviewer, false),
            Some("gemini-4-neon")
        );
        assert_eq!(
            super::live_agy_review_member_model("agy", AgyReviewer, true),
            Some("gemini-4-hydrogen")
        );
        assert_eq!(
            super::live_agy_review_member_model("agy", ClaudeReviewer, true),
            Some("gemini-4-neon")
        );
    }

    /// Acceptance: `--driver codex` resolves in the registry and the
    /// dispatch capability gate evaluates against Codex's real `CapabilitySet`
    /// — not a registry-lookup failure.
    #[test]
    fn codex_dispatch_gate_uses_declared_capability_set() {
        use boss_protocol::TaskKind;

        let reg = default_registry();
        let resolver = reg.resolver("codex").expect("codex is registered");
        // Chore is phase-1 eligible; gate must succeed (no Refuse) against
        // Codex's declared set.
        let plan = resolver
            .check_dispatch(&TaskKind::Chore, None)
            .expect("Codex CapabilitySet must clear the chore dispatch gate");
        assert_eq!(plan.driver_name, "codex");
        assert!(
            plan.provided.contains(&Capability::Spawn),
            "gate must see Codex's declared Spawn, not an empty set: {:?}",
            plan.provided
        );
        assert!(
            plan.provided.contains(&Capability::ToolUseInterception),
            "ToolUseInterception is declared deny-only: {:?}",
            plan.provided
        );
        assert!(
            plan.degraded.contains(&Capability::ToolProvisioning)
                || !plan.provided.contains(&Capability::ToolProvisioning),
            "ToolProvisioning must be absent/degraded for Codex: {plan:?}"
        );
        // Design/Investigation/DesignPostmortem all require-strict
        // ToolUseInterception + StructuredOutput (Codex-eligibility Phase 2);
        // Codex provides both, so every document-producing kind clears the gate.
        for kind in [TaskKind::Design, TaskKind::Investigation, TaskKind::DesignPostmortem] {
            resolver
                .check_dispatch(&kind, None)
                .unwrap_or_else(|e| panic!("Codex provides ToolUseInterception + StructuredOutput for {kind:?}: {e}"));
        }
    }

    /// Acceptance: `--driver grok` resolves in the registry and the
    /// dispatch capability gate evaluates against Grok's real `CapabilitySet`
    /// — not a registry-lookup failure.
    #[test]
    fn grok_dispatch_gate_uses_declared_capability_set() {
        use boss_protocol::TaskKind;

        let reg = default_registry();
        let resolver = reg.resolver("grok").expect("grok is registered");
        // Chore is phase-1 eligible; gate must succeed (no Refuse) against
        // Grok's declared set.
        let plan = resolver
            .check_dispatch(&TaskKind::Chore, None)
            .expect("Grok CapabilitySet must clear the chore dispatch gate");
        assert_eq!(plan.driver_name, "grok");
        assert!(
            plan.provided.contains(&Capability::Spawn),
            "gate must see Grok's declared Spawn, not an empty set: {:?}",
            plan.provided
        );
        assert!(
            plan.provided.contains(&Capability::ToolUseInterception),
            "ToolUseInterception is declared deny-only: {:?}",
            plan.provided
        );
        assert!(
            plan.degraded.contains(&Capability::ToolProvisioning)
                || !plan.provided.contains(&Capability::ToolProvisioning),
            "ToolProvisioning must be absent/degraded for Grok: {plan:?}"
        );
        // Design/Investigation/DesignPostmortem all require-strict
        // ToolUseInterception + StructuredOutput (Codex-eligibility Phase 2);
        // Grok provides both, so every document-producing kind clears the gate.
        for kind in [TaskKind::Design, TaskKind::Investigation, TaskKind::DesignPostmortem] {
            resolver
                .check_dispatch(&kind, None)
                .unwrap_or_else(|e| panic!("Grok provides ToolUseInterception + StructuredOutput for {kind:?}: {e}"));
        }
    }

    /// Acceptance: `--driver agy` resolves in the registry and the
    /// dispatch capability gate evaluates against Agy's real `CapabilitySet`.
    #[test]
    fn agy_dispatch_gate_uses_declared_capability_set() {
        use boss_protocol::TaskKind;

        let reg = default_registry();
        let resolver = reg.resolver("agy").expect("agy is registered");
        let plan = resolver
            .check_dispatch(&TaskKind::Chore, None)
            .expect("Agy CapabilitySet must clear the chore dispatch gate");
        assert_eq!(plan.driver_name, "agy");
        assert!(
            plan.provided.contains(&Capability::Spawn),
            "gate must see Agy's declared Spawn, not an empty set: {:?}",
            plan.provided
        );
        assert!(
            plan.provided.contains(&Capability::ToolUseInterception),
            "ToolUseInterception is declared rewrite-or-deny: {:?}",
            plan.provided
        );
        assert!(
            plan.degraded.contains(&Capability::CommandOutcomeObservation)
                || !plan.provided.contains(&Capability::CommandOutcomeObservation),
            "CommandOutcomeObservation must be absent/degraded for Agy: {plan:?}"
        );
        for kind in [TaskKind::Design, TaskKind::Investigation, TaskKind::DesignPostmortem] {
            resolver
                .check_dispatch(&kind, None)
                .unwrap_or_else(|e| panic!("Agy provides ToolUseInterception + StructuredOutput for {kind:?}: {e}"));
        }
    }

    /// Acceptance for Phase 2 of the Grok rollout (agent-driver design doc
    /// §"Which work-item kinds are Grok-eligible"): the dispatch gate must
    /// resolve for `grok` on every document-producing kind — not just
    /// Design — because `KindRequirements::for_kind` escalates
    /// `StructuredOutput` + `ToolUseInterception` identically for Design,
    /// Investigation, and DesignPostmortem, and Grok's declared
    /// `CapabilitySet` provides both. A second driver missing either
    /// capability must be refused cleanly for the same three kinds, proving
    /// the gate is a real check rather than one that happens to pass for
    /// every driver.
    #[test]
    fn grok_dispatch_gate_covers_all_document_producing_kinds() {
        use boss_protocol::TaskKind;

        let reg = default_registry();
        let resolver = reg.resolver("grok").expect("grok is registered");
        for kind in [TaskKind::Design, TaskKind::Investigation, TaskKind::DesignPostmortem] {
            let plan = resolver
                .check_dispatch(&kind, None)
                .unwrap_or_else(|e| panic!("Grok must clear the {kind:?} dispatch gate: {e}"));
            assert!(
                plan.provided.contains(&Capability::StructuredOutput),
                "{kind:?} must see Grok's declared StructuredOutput: {:?}",
                plan.provided,
            );
            assert!(
                plan.provided.contains(&Capability::ToolUseInterception),
                "{kind:?} must see Grok's declared ToolUseInterception: {:?}",
                plan.provided,
            );
            // Grok's undeclared capabilities must degrade rather than being
            // silently treated as provided, even under this kind's escalation.
            assert!(
                plan.degraded.contains(&Capability::ToolProvisioning),
                "{kind:?} must degrade Grok's absent ToolProvisioning: {plan:?}",
            );
            assert!(
                plan.degraded.contains(&Capability::AwaitingInputSignal),
                "{kind:?} must degrade Grok's absent AwaitingInputSignal: {plan:?}",
            );
            assert!(
                plan.degraded.contains(&Capability::CommandOutcomeObservation),
                "{kind:?} must degrade Grok's absent CommandOutcomeObservation: {plan:?}",
            );
        }

        // A driver that declares neither StructuredOutput nor
        // ToolUseInterception must be refused for every document-producing
        // kind, not just Design.
        let incomplete: Arc<dyn AgentDriver> = Arc::new(StubDriver::new(
            stub_descriptor(),
            CapabilitySet::new([Capability::Spawn, Capability::PromptComposition]),
        ));
        let reg = default_registry().with_driver("incomplete", incomplete);
        let resolver = reg.resolver("incomplete").expect("incomplete is registered");
        for kind in [TaskKind::Design, TaskKind::Investigation, TaskKind::DesignPostmortem] {
            let err = resolver
                .check_dispatch(&kind, None)
                .expect_err("a driver missing StructuredOutput/ToolUseInterception must be refused");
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
        // Control: the same stub is also missing WorkspaceProvisioning and
        // PermissionPolicy (both Refuse-by-default), so it already fails the
        // gate for a non-escalated kind like Chore. That the escalated kinds
        // above additionally refuse StructuredOutput/ToolUseInterception —
        // which Chore does not require-strict — is what actually shows the
        // escalation is kind-scoped, not just "this stub fails everything".
        let chore_err = resolver
            .check_dispatch(&TaskKind::Chore, None)
            .expect_err("the incomplete stub is missing WorkspaceProvisioning/PermissionPolicy too");
        assert!(
            !chore_err.refused.contains(&Capability::StructuredOutput),
            "Chore must not refuse StructuredOutput (not required-strict for Chore): {:?}",
            chore_err.refused,
        );
        assert!(
            !chore_err.refused.contains(&Capability::ToolUseInterception),
            "Chore must not refuse ToolUseInterception (not required-strict for Chore): {:?}",
            chore_err.refused,
        );
    }

    /// Eligibility must agree with the dispatch gate for every registered
    /// driver and every task kind — asserted against `check_dispatch` itself
    /// rather than a hand-written expectation, so this stays true when a
    /// `KindRequirements` change lands or a driver's `CapabilitySet` moves.
    #[test]
    fn eligible_drivers_for_kind_agrees_with_the_dispatch_gate() {
        use boss_protocol::TaskKind;

        let reg = default_registry();
        let candidates: Vec<&'static str> = {
            let mut slugs: Vec<&'static str> = reg.slugs().collect();
            slugs.sort_unstable();
            slugs
        };
        for kind in TaskKind::ALL {
            let eligible = reg.eligible_drivers_for_kind(kind, None, &candidates);
            for slug in &candidates {
                let gate_ok = reg.resolver(slug).unwrap().check_dispatch(kind, None).is_ok();
                assert_eq!(
                    eligible.contains(slug),
                    gate_ok,
                    "{slug} eligibility for {kind:?} must match the dispatch gate",
                );
            }
        }
    }

    /// An unregistered slug is refused, not assumed eligible: allocation
    /// must never hand a row to a driver this binary cannot even resolve.
    #[test]
    fn eligible_drivers_for_kind_fails_closed_on_an_unknown_slug() {
        use boss_protocol::TaskKind;

        let reg = default_registry();
        assert_eq!(
            reg.eligible_drivers_for_kind(&TaskKind::Chore, None, &["copilot", "claude"]),
            vec!["claude"],
        );
        assert!(
            reg.eligible_drivers_for_kind(&TaskKind::Chore, None, &["copilot"])
                .is_empty(),
            "an unknown slug must not be reported eligible",
        );
    }

    /// A driver that lacks a capability a kind marks required-strict is
    /// excluded — the mechanism the document-producing kinds rely on. Uses a
    /// stub with a deliberately thin `CapabilitySet` so the case is covered
    /// even while all built-in drivers happen to clear every gate.
    #[test]
    fn eligible_drivers_for_kind_excludes_a_driver_the_kind_refuses() {
        use boss_protocol::TaskKind;

        let mut descriptor = stub_descriptor();
        descriptor.name = "thin";
        // Everything a `Chore` needs (no Refuse-on-absence capability
        // missing), but no StructuredOutput / ToolUseInterception — which
        // `Design` marks required-strict.
        let thin: Arc<dyn AgentDriver> = Arc::new(StubDriver::new(
            descriptor,
            CapabilitySet::new([
                Capability::Spawn,
                Capability::WorkspaceProvisioning,
                Capability::PermissionPolicy,
                Capability::PromptComposition,
            ]),
        ));
        let reg = default_registry().with_driver("thin", thin);

        assert!(
            reg.eligible_drivers_for_kind(&TaskKind::Chore, None, &["thin"])
                .contains(&"thin"),
            "a chore has no required-strict escalations, so the thin driver clears it",
        );
        assert!(
            reg.eligible_drivers_for_kind(&TaskKind::Design, None, &["thin"])
                .is_empty(),
            "Design require-stricts StructuredOutput + ToolUseInterception, which the thin driver lacks",
        );
    }
    /// Conflict resolution and CI remediation are not Codex/Grok-eligible
    /// today: both driver design docs stage that (Phase 3 — "review and
    /// conflict resolution") behind the merge-conflict telemetry path, which
    /// is `Capability::CommandOutcomeObservation` in this crate's vocabulary.
    /// Neither Codex nor Grok declares it, so both must be excluded once the
    /// execution kind is known — this is what keeps allocation
    /// (`boss_engine_core::work::driver_allocation`) from routing these two
    /// kinds to codex/grok just because their underlying `tasks.kind` (e.g.
    /// `Chore`) clears every driver's gate on its own.
    #[test]
    fn eligible_drivers_for_kind_excludes_codex_and_grok_from_conflict_resolution_and_ci_remediation() {
        use boss_protocol::{ExecutionKind, TaskKind};

        let reg = default_registry();
        let candidates = ["codex", "claude", "grok", "agy", "agy-3p"];
        for execution_kind in [ExecutionKind::ConflictResolution, ExecutionKind::CiRemediation] {
            // The underlying task row can be any ordinary implementation
            // kind — the point is that the escalation comes from the
            // execution, not the task.
            let eligible = reg.eligible_drivers_for_kind(&TaskKind::Chore, Some(&execution_kind), &candidates);
            assert_eq!(
                eligible,
                vec!["claude"],
                "{execution_kind} must stay claude-only until CommandOutcomeObservation is declared elsewhere",
            );
        }
        // The same task kind with no execution context (or an execution kind
        // that carries no escalation) is unaffected — codex/grok/agy/agy-3p still
        // clear an ordinary chore.
        assert_eq!(
            reg.eligible_drivers_for_kind(&TaskKind::Chore, None, &candidates),
            vec!["codex", "claude", "grok", "agy", "agy-3p"],
        );
        assert_eq!(
            reg.eligible_drivers_for_kind(&TaskKind::Chore, Some(&ExecutionKind::ChoreImplementation), &candidates),
            vec!["codex", "claude", "grok", "agy", "agy-3p"],
        );
    }

    #[test]
    fn slugs_enumerates_every_registered_driver() {
        let reg = default_registry();
        let slugs: Vec<&str> = reg.slugs().collect();
        assert!(!slugs.is_empty(), "default registry must register built-in drivers");
        let unique: std::collections::BTreeSet<&str> = slugs.iter().copied().collect();
        assert_eq!(unique.len(), slugs.len(), "enumerated slugs must be unique");
        for slug in slugs {
            let driver = reg
                .require(slug)
                .unwrap_or_else(|e| panic!("enumerated slug must resolve: {slug}: {e}"));
            assert_eq!(driver.descriptor().name, slug);
        }
    }

    /// The `boss` command line checks an explicit `--driver`/`--model` pair with
    /// `boss_driver_model_compat` instead of linking this crate. The two must
    /// agree for every registered driver, and a driver added without a
    /// vocabulary entry there must fail here rather than pass through unchecked.
    #[test]
    fn model_compat_matches_every_registered_driver_menu() {
        let reg = default_registry().with_bedrock_opencode_acp(true);
        let probes = [
            "opus",
            "sonnet",
            "haiku",
            "fable",
            "claude-opus-4-7",
            "claude-sonnet-5.5",
            "claude-opus-5-5-high",
            "claude-opus-5-5-xhigh",
            "gpt-6-astra",
            "codex-auto-review",
            "grok-4.6",
            "gemini-helium-high",
            "gemini-4-neon-xhigh",
            "gemini-4-carbon-xhigh",
            "amazon-ergo",
            "global.amazon.ergo-1.0",
            "amazon-bedrock/global.amazon.ergo-1.0",
            "auto",
            "",
        ];
        for slug in reg.slugs() {
            let menu = reg.require(slug).expect("registered slug").descriptor().model_menu;
            for model in probes {
                assert_eq!(
                    boss_driver_model_compat::driver_accepts_model(slug, model),
                    Some(menu.accepts_model(model)),
                    "driver `{slug}` disagrees with the model vocabulary about `{model}`"
                );
            }
        }
    }

    #[test]
    fn unknown_slug_returns_none() {
        let reg = default_registry();
        assert!(reg.get("copilot").is_none());
        assert!(reg.resolver("not-a-driver").is_none());
        assert!(reg.require("not-a-driver").is_err());
    }

    #[test]
    fn resolver_for_claude_succeeds() {
        let reg = default_registry();
        assert!(reg.resolver("claude").is_some());
        assert!(reg.require("claude").is_ok());
    }

    #[test]
    fn resolver_for_codex_succeeds() {
        let reg = default_registry();
        assert!(reg.resolver("codex").is_some());
        assert!(reg.require("codex").is_ok());
    }

    #[test]
    fn resolver_for_grok_succeeds() {
        let reg = default_registry();
        assert!(reg.resolver("grok").is_some());
        assert!(reg.require("grok").is_ok());
    }

    #[test]
    fn resolver_for_agy_succeeds() {
        let reg = default_registry();
        assert!(reg.resolver("agy").is_some());
        assert!(reg.require("agy").is_ok());
    }

    #[test]
    fn resolver_for_agy_3p_succeeds() {
        let reg = default_registry();
        assert!(reg.resolver("agy-3p").is_some());
        assert!(reg.require("agy-3p").is_ok());
        assert_eq!(reg.require("agy-3p").unwrap().descriptor().harness, crate::HARNESS_AGY);
        assert_eq!(reg.require("agy-3p").unwrap().descriptor().name, "agy-3p");
    }

    /// Acceptance for the call-site cutover: a second registered driver
    /// resolved by slug must be the object whose trait methods run — not
    /// Claude. Proves `require` is the mechanism production sites use to
    /// stop hardcoding `ClaudeDriver`.
    #[test]
    fn require_routes_spawn_invocation_to_registered_non_claude_driver() {
        let mut descriptor = stub_descriptor();
        descriptor.name = "tracking";
        descriptor.binary = "tracking-cli";
        let tracking: Arc<dyn AgentDriver> =
            Arc::new(StubDriver::new(descriptor, CapabilitySet::new([Capability::Spawn])));
        let reg = default_registry().with_driver("tracking", Arc::clone(&tracking));
        let resolved = reg.require("tracking").expect("tracking is registered");

        assert!(
            Arc::ptr_eq(&resolved, &tracking),
            "require must return the registered driver Arc, not a Claude fallback",
        );

        let plan = resolved.spawn_invocation(SpawnRequest {
            model: "tracking-model",
            effort: None,
            settings_path: None,
            non_opus_auto_mode: false,
            permission_mode_override: None,
            run_id: None,
        });
        // StubDriver emits `{binary} --model {model}\n` — deliberately
        // distinct from Claude's command line.
        assert_eq!(plan.command, "tracking-cli --model tracking-model\n");
        assert!(
            !plan.command.starts_with("claude"),
            "resolved non-Claude driver must not emit a Claude command line",
        );

        // Sanity: the default slug still resolves to Claude.
        let claude = reg.require("claude").unwrap();
        let claude_plan = claude.spawn_invocation(SpawnRequest {
            model: "opus",
            effort: None,
            settings_path: None,
            non_opus_auto_mode: false,
            permission_mode_override: None,
            run_id: None,
        });
        assert!(
            claude_plan
                .command
                .starts_with("python3 -I .claude/initial-prompt.py claude "),
            "claude slug must still resolve to ClaudeDriver",
        );
    }

    #[test]
    fn with_driver_registers_stub_for_lookup() {
        let driver = StubDriver::new(stub_descriptor(), CapabilitySet::new([Capability::Spawn]));
        let reg = default_registry().with_driver("stub", Arc::new(driver));
        assert_eq!(reg.require("stub").unwrap().descriptor().name, "stub");
    }

    /// A driver that declares `OneTurnPerProcess` is refused rather than
    /// silently getting the pre-classification-machinery treatment back —
    /// see `refuse_one_turn_per_process`'s doc for why.
    #[test]
    fn refuse_one_turn_per_process_panics_on_a_one_shot_declaration() {
        let driver = StubDriver::new(stub_descriptor(), CapabilitySet::new([Capability::Spawn]))
            .with_worker_process_lifetime(WorkerProcessLifetime::OneTurnPerProcess);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            refuse_one_turn_per_process("stub", &driver);
        }));
        assert!(
            result.is_err(),
            "registering a OneTurnPerProcess-declaring driver must panic",
        );
    }

    /// The same guard must not fire for a driver that declares the default
    /// (`Persistent`) lifetime — every built-in driver, and the common case
    /// for a new one.
    #[test]
    fn refuse_one_turn_per_process_allows_persistent() {
        let driver = StubDriver::new(stub_descriptor(), CapabilitySet::new([Capability::Spawn]));
        refuse_one_turn_per_process("stub", &driver);
    }

    #[test]
    fn built_in_drivers_declare_expected_harnesses_and_predicates() {
        let reg = default_registry();
        let mut harnesses = std::collections::BTreeSet::new();
        for slug in reg.slugs() {
            let expected_harness = match slug {
                "claude" => crate::HARNESS_CLAUDE,
                "codex" => crate::HARNESS_CODEX,
                "bedrock" | "openrouter" => crate::HARNESS_OPENCODE,
                "grok" => crate::HARNESS_GROK,
                "agy" | "agy-3p" => crate::HARNESS_AGY,
                "kiro" => crate::HARNESS_KIRO,
                other => panic!("built-in driver '{other}' has no expected harness in test"),
            };
            let driver = reg.require(slug).unwrap_or_else(|e| panic!("{slug}: {e}"));
            let descriptor = driver.descriptor();
            assert_eq!(descriptor.harness, expected_harness, "{slug}");
            assert!(descriptor.uses_harness(expected_harness), "{slug}");
            assert_eq!(
                descriptor.is_agy_harness(),
                expected_harness == crate::HARNESS_AGY,
                "{slug}"
            );
            harnesses.insert(expected_harness);
        }
        assert!(!harnesses.is_empty(), "built-in drivers must declare harnesses");
        for harness in harnesses {
            let mut expected: Vec<&str> = reg
                .slugs()
                .filter(|slug| reg.require(slug).unwrap().descriptor().uses_harness(harness))
                .collect();
            expected.sort_unstable();
            assert_eq!(reg.slugs_for_harness(harness), expected, "harness {harness}");
        }
    }

    #[test]
    fn slugs_for_harness_returns_every_slug_sharing_the_agy_harness() {
        let reg = default_registry().with_driver(
            "agy-harness-alias",
            Arc::new(crate::test_support::AgyHarnessAliasDriver::new("agy-harness-alias")),
        );
        let agy_slugs = reg.slugs_for_harness(crate::HARNESS_AGY);
        assert_eq!(agy_slugs, vec!["agy", "agy-3p", "agy-harness-alias"]);
        let tmp = tempfile::tempdir().unwrap();
        let homes = tmp.path().join("boss-agy-homes");
        let _env = crate::agy::test_environment::env_for_provision(&homes);
        let store = crate::transcript_store::transcript_store_root().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        for slug in agy_slugs {
            let driver = reg.require(slug).unwrap();
            let run_id = format!("run-{slug}");
            let state = runtime
                .block_on(driver.provision_workspace(&workspace, "prompt", &run_id))
                .unwrap()
                .unwrap();
            let process_home = crate::agy::AgyRuntimeState::from_driver_runtime_state(&state)
                .unwrap()
                .process_home;
            let brain = process_home.join(".gemini/antigravity-cli/brain");
            let expected = std::fs::canonicalize(store.join(&run_id).join("transcripts/agy/sessions")).unwrap();
            assert_eq!(
                std::fs::read_link(&brain).unwrap().canonicalize().unwrap(),
                expected,
                "{slug}"
            );
            assert_eq!(
                driver.transcript_containment_root(&run_id).unwrap(),
                Some(expected.clone()),
                "{slug}"
            );
            let stamped = brain.join("cid/.system_generated/logs/transcript_full.jsonl");
            std::fs::create_dir_all(stamped.parent().unwrap()).unwrap();
            std::fs::write(&stamped, "transcript\n").unwrap();
            let recorded = driver
                .transcript_path_for_session(&serde_json::json!({
                    "hookEventName": "Stop",
                    "conversationId": "cid",
                    "transcriptPath": stamped,
                }))
                .unwrap();
            let durable = expected.join("cid/.system_generated/logs/transcript_full.jsonl");
            assert_eq!(std::path::Path::new(&recorded), durable, "{slug}");
            runtime
                .block_on(driver.teardown_workspace(Some(tmp.path()), &run_id, Some(&state)))
                .unwrap();
            assert!(!stamped.exists(), "{slug} teardown must reclaim the temporary path");
            assert_eq!(
                crate::transcript_store::persistable_transcript_path(&stamped)
                    .canonicalize()
                    .unwrap(),
                durable,
                "{slug}"
            );
            assert_eq!(std::fs::read_to_string(recorded).unwrap(), "transcript\n");
            assert_eq!(
                driver.transcript_containment_root(&run_id).unwrap(),
                Some(expected),
                "{slug}"
            );
        }
    }

    #[test]
    fn registered_kiro_is_resolvable_for_dispatch_guards_and_transcripts() {
        let registry = DriverRegistry::default();
        assert!(registry.get("kiro").is_some());
        assert!(registry.require("kiro").is_ok());
        assert!(registry.slugs().any(|s| s == "kiro"));
        let guard_driver = registry
            .require_for_guard("kiro")
            .expect("kiro should be resolvable for guard/integrity checks");
        assert_eq!(guard_driver.descriptor().name, "kiro");
        let transcript_driver = registry
            .require_for_transcript("kiro")
            .expect("kiro should be resolvable for read-only transcript parsing");
        assert_eq!(transcript_driver.descriptor().name, "kiro");
        assert!(Arc::ptr_eq(&transcript_driver, guard_driver));
        let dispatchable = registry.require_for_guard("claude").unwrap();
        assert!(Arc::ptr_eq(dispatchable, registry.get("claude").unwrap()));
        assert_eq!(
            registry.require_for_guard("unknown").err().unwrap().to_string(),
            registry.require("unknown").err().unwrap().to_string(),
        );
    }
}
