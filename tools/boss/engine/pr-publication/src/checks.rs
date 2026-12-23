//! What a check observation establishes about a PR's required checks.

use boss_github::LeafVerdict;
use boss_observation_contracts::ci_observations::{CheckRole, CiChecks, CiCompleteness};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequiredChecks {
    /// Every check on the head was returned and none is a required CI check.
    NoneRequired,
    Passed,
    Pending,
    Failed,
    /// Missing or partial data. An empty check list is this, not
    /// [`Self::NoneRequired`]: checks may simply not be registered yet.
    Unknown,
}

/// Review and merge-queue checks do not count.
pub fn required_checks(checks: Option<&CiChecks>) -> RequiredChecks {
    let Some(checks) = checks.filter(|checks| checks.completeness == CiCompleteness::Complete) else {
        return RequiredChecks::Unknown;
    };
    let mut result = RequiredChecks::NoneRequired;
    for check in checks.checks.iter().filter(|c| c.required && c.role == CheckRole::Ci) {
        match check.verdict {
            LeafVerdict::Fail { .. } => return RequiredChecks::Failed,
            LeafVerdict::InFlight => result = RequiredChecks::Pending,
            LeafVerdict::Pass if result == RequiredChecks::NoneRequired => result = RequiredChecks::Passed,
            LeafVerdict::Pass => {}
        }
    }
    result
}
