//! What a check observation establishes about a PR's required checks.

use std::collections::BTreeSet;

use boss_github::LeafVerdict;
use boss_observation_contracts::ci_observations::{CheckRole, CiChecks, CiCompleteness};

/// The check names the base branch requires, as GitHub reports its rules.
///
/// A check rollup cannot say this: GitHub leaves out a required check that has
/// not reported yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequiredContexts {
    /// The complete set, which may be empty.
    Known(BTreeSet<String>),
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequiredChecks {
    /// The base branch is known to require nothing and no listed check is a
    /// required CI check.
    NoneRequired,
    Passed,
    Pending,
    Failed,
    /// Missing or partial data, including an unknown required set.
    Unknown,
}

/// Review and merge-queue checks do not count towards the verdict, but a
/// required name they report under counts as present.
pub fn required_checks(checks: Option<&CiChecks>, required: &RequiredContexts) -> RequiredChecks {
    let Some(checks) = checks else {
        return RequiredChecks::Unknown;
    };
    if matches!(checks.completeness, CiCompleteness::Incomplete { .. }) {
        return RequiredChecks::Unknown;
    }
    let names = match required {
        RequiredContexts::Known(names) => Some(names),
        RequiredContexts::Unknown => None,
    };
    let (mut passed, mut pending) = (false, false);
    for check in checks
        .checks
        .iter()
        .filter(|c| c.role == CheckRole::Ci && (c.required || names.is_some_and(|n| n.contains(&c.name))))
    {
        match check.verdict {
            LeafVerdict::Fail { .. } => return RequiredChecks::Failed,
            LeafVerdict::InFlight => pending = true,
            LeafVerdict::Pass => passed = true,
        }
    }
    let absent = names.is_some_and(|names| {
        names
            .iter()
            .any(|name| checks.checks.iter().all(|check| &check.name != name))
    });
    match names {
        _ if pending || absent => RequiredChecks::Pending,
        None => RequiredChecks::Unknown,
        Some(_) if passed => RequiredChecks::Passed,
        // A missing rollup proves nothing about checks that are required.
        Some(names) if names.is_empty() => RequiredChecks::NoneRequired,
        Some(_) if checks.completeness == CiCompleteness::Complete => RequiredChecks::Passed,
        Some(_) => RequiredChecks::Pending,
    }
}
