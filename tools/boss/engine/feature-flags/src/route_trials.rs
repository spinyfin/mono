//! Route-trial declarations: a measured share of eligible work for a new
//! driver, model, or role.
//!
//! A trial is a flag file in `src/flags/` that also exports a `TRIAL`
//! [`RouteTrialSpec`]. The build collects those constants into
//! [`crate::ROUTE_TRIAL_REGISTRY`] the way it collects `EXPERIMENT` constants.
//! Candidate, eligibility, share and guardrails are named by string so this
//! crate takes no engine dependency.
//!
//! The owner's control is on or off. [`RouteTrialSpec::treatment_buckets`] is
//! compiled into the key: changing the share changes who is enrolled, which
//! is a new population and therefore a new key. There is no `_ab_split`
//! companion. One trial occupies [`ExperimentLane::Routing`] at a time.

use crate::experiment_key::const_str_eq;
use crate::{ExperimentArm, ExperimentState, ROUTE_TRIAL_REGISTRY};

/// One trial's registry entry, collected from `pub const TRIAL` in a
/// `src/flags/` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteTrialSpec {
    /// Stable key. Also the name of the trial's own flag. A key names one
    /// share and eligibility for its whole life; changing either is a new key,
    /// and a key is never reused once the trial graduates or is dropped.
    pub key: &'static str,
    /// Driver or model the treatment arm is sent to.
    pub candidate: TrialCandidate,
    /// Who is eligible, evaluated on the family's root row before routing.
    pub eligibility: TrialEligibility,
    /// Treatment share in `[1, 99]`: families whose bucket is below this are
    /// treatment, the rest are control. Compiled into [`Self::key`].
    pub treatment_buckets: u8,
    /// Named guardrails and sample sizes the readout and pause path consume.
    pub guardrails: TrialGuardrails,
}

impl RouteTrialSpec {
    /// Build-generated constructor. Fails const evaluation, and so the build,
    /// when the declared key differs from the name of the file declaring it.
    pub(crate) const fn collected(spec: Self, file_stem: &str) -> Self {
        assert!(
            const_str_eq(spec.key, file_stem),
            "a declared trial's key must equal its src/flags/<key>.rs file name"
        );
        spec
    }
}

// The generator emits the only call sites. Mention the constructor so a
// production crate with no declared trial still compiles it.
const _: fn(RouteTrialSpec, &str) -> RouteTrialSpec = RouteTrialSpec::collected;

/// The candidate a treatment launch is sent to. Named by string so this crate
/// does not depend on the driver catalogue; an engine test fails if a trial
/// names an unknown driver or a class the candidate cannot run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrialCandidate {
    /// Every eligible treatment launch goes to this driver slug.
    Driver(&'static str),
    /// Every eligible treatment launch goes to this model on an existing driver.
    Model { driver: &'static str, model: &'static str },
}

/// Eligibility over work classes, review roles, effort, reasoning, products
/// and repositories. Class and role select which launches of an enrolled
/// family the trial covers; [`Self::root`] is evaluated once on the root row.
/// Empty `roles` means that dimension is unrestricted. `classes` must be
/// non-empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrialEligibility {
    pub classes: &'static [&'static str],
    pub roles: &'static [&'static str],
    pub root: TrialRootEligibility,
}

/// Conditions evaluated once on the family's root row, using attributes fixed
/// before routing. Empty `effort_levels` or `reasoning` means that dimension
/// is unrestricted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrialRootEligibility {
    pub effort_levels: &'static [&'static str],
    pub reasoning: &'static [&'static str],
    pub products: Products,
    pub repos: Repos,
}

/// Product filter on the family's root row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Products {
    All,
    Only(&'static [&'static str]),
}

/// Repository filter on the repository the root row's execution resolved to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repos {
    All,
    Only(&'static [&'static str]),
}

/// Guardrails named by string. The implementation profile uses merge, first-CI
/// and revision metrics at a 40-family read; a document profile names its own
/// metrics, horizon and sample size. Acceptance limits are later readout
/// concerns; the declaration only names which profile and metrics apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrialGuardrails {
    /// `"implementation"` or `"document"`.
    pub profile: &'static str,
    /// Metric names the readout and pause path evaluate, for example
    /// `"merge_rate"`, `"first_ci"`, `"revision"`.
    pub metrics: &'static [&'static str],
    /// Enrolled families at which guardrails are read.
    pub read_at_families: u32,
    /// Minimum mature sample per arm for the comparability gate.
    pub min_mature_sample_per_arm: u32,
    /// Observation horizon for document work, named by string. `None` for
    /// implementation trials.
    pub observation_horizon: Option<&'static str>,
}

impl TrialGuardrails {
    /// Implementation profile: merge rate, first CI and revisions, read at 40
    /// families, 15 per arm. Matches the standing experiment gates.
    pub const DEFAULT: Self = Self {
        profile: "implementation",
        metrics: &["merge_rate", "first_ci", "revision"],
        read_at_families: 40,
        min_mature_sample_per_arm: 15,
        observation_horizon: None,
    };
}

/// All declared trials in lane-priority order.
pub use crate::ROUTE_TRIAL_REGISTRY as ROUTE_TRIALS;

/// Registry entry for `key`, if a trial is currently declared.
pub fn route_trial_spec(key: &str) -> Option<RouteTrialSpec> {
    ROUTE_TRIAL_REGISTRY.iter().find(|spec| spec.key == key).copied()
}

/// Whether `spec` occupies [`crate::ExperimentLane::Routing`] under `flag`.
///
/// A trial that is on is splitting at its compiled-in share, so it occupies
/// the lane. There is no all-families mode and no split companion.
fn occupies_routing_lane(spec: &RouteTrialSpec, flag: &dyn Fn(&str) -> bool) -> bool {
    flag(spec.key)
}

/// Resolve what trial `key` is doing from flag values, in `specs`.
///
/// An unregistered key is [`ExperimentState::Off`]. Trials are not gated by
/// `token_experiments`: the trial's own flag is the switch. One trial occupies
/// the Routing lane at a time; the first in `specs` that is on runs and the
/// rest resolve to [`ExperimentState::Held`]. A running trial is always
/// [`ExperimentState::Split`] at its compiled-in share.
pub fn trial_state(specs: &[RouteTrialSpec], key: &str, flag: &dyn Fn(&str) -> bool) -> ExperimentState {
    let Some(spec) = specs.iter().find(|spec| spec.key == key) else {
        return ExperimentState::Off;
    };
    if !occupies_routing_lane(spec, flag) {
        return ExperimentState::Off;
    }
    if let Some(holder) = specs.iter().find(|other| occupies_routing_lane(other, flag))
        && holder.key != spec.key
    {
        return ExperimentState::Held { holder: holder.key };
    }
    ExperimentState::Split
}

/// The arm a family with `bucket` (in `[0, 100)`) is assigned in a trial in
/// `state` whose share is `treatment_buckets`, or `None` when it is not running.
///
/// Below `treatment_buckets` is treatment. The share is part of the trial's
/// key, not a live setting, so a readout can recover the population from the
/// key alone.
pub fn assign_trial_arm(state: ExperimentState, bucket: u8, treatment_buckets: u8) -> Option<ExperimentArm> {
    debug_assert!(
        (1..100).contains(&treatment_buckets),
        "treatment_buckets must be in 1..=99"
    );
    match state {
        ExperimentState::Off | ExperimentState::Held { .. } => None,
        ExperimentState::Split | ExperimentState::All if bucket < treatment_buckets => Some(ExperimentArm::Treatment),
        ExperimentState::Split | ExperimentState::All => Some(ExperimentArm::Control),
    }
}
