//! The creation trigger recorded on an engine-created CI-fix revision.

use boss_protocol::{CreationTrigger, TriggerCiBuild};

use super::*;

/// What caused a CI-fix revision: the PR, the remediation attempt, the failing
/// head and the first failing check's build.
pub(super) fn ci_failure_trigger(
    candidate: &PendingMergeCheck,
    failures: &[RequiredCheckFailure],
    attempt: &CiRemediation,
) -> CreationTrigger {
    let build = failures
        .iter()
        .map(|failure| failure.target_url.as_str())
        .find(|url| !url.is_empty())
        .map(|url| TriggerCiBuild {
            number: crate::ci_log_reader::parse_buildkite_build_id(url).and_then(|id| id.parse().ok()),
            url: Some(url.to_owned()),
        });
    CreationTrigger::CiFailure {
        pr: crate::work::trigger_pull_request(&candidate.pr_url),
        remediation_id: attempt.id.clone(),
        head_sha: Some(attempt.head_sha_at_trigger.clone()).filter(|sha| !sha.is_empty()),
        build,
    }
}
