//! Per-check worker retry receipts must not affect unrelated failing checks.
use crate::RequiredCheckFailure;
use crate::ci_watch::encode_failed_checks;
use boss_work_db::WorkDb;

pub(crate) struct ReadyChecks {
    pub failures: Vec<RequiredCheckFailure>,
    pub already_retried: bool,
    pub overdue: bool,
    pub durable_flake: bool,
}

pub(crate) fn checks_ready_for_repair(
    work_db: &WorkDb,
    work_item_id: &str,
    head_sha: &str,
    failures: &[RequiredCheckFailure],
    excluded_checks: &[String],
) -> ReadyChecks {
    let repair_after_retry = work_db.ci_retry_requires_repair_enabled().unwrap_or(true);
    let durable_flake = repair_after_retry
        && failures
            .iter()
            .any(|f| boss_github::check_runs::is_failed_flaky_changed_test(&f.name, &f.conclusion));
    let mut already_retried = false;
    let mut overdue = false;
    let failures: Vec<_> = failures
        .iter()
        .filter(|f| !excluded_checks.iter().any(|name| name == &f.name))
        .filter(|f| !durable_flake || boss_github::check_runs::is_failed_flaky_changed_test(&f.name, &f.conclusion))
        .filter(|failure| {
            let retried = repair_after_retry
                && work_db
                    .ci_check_was_retried(work_item_id, head_sha, &failure.name)
                    .unwrap_or(false);
            if retried
                && !durable_flake
                && !work_db
                    .ci_retry_has_failed_again(
                        work_item_id,
                        head_sha,
                        &encode_failed_checks(std::slice::from_ref(*failure)),
                    )
                    .unwrap_or(false)
            {
                overdue |= work_db
                    .ci_check_retry_is_overdue(work_item_id, head_sha, &failure.name)
                    .unwrap_or(false);
                return false;
            }
            already_retried |= retried;
            true
        })
        .cloned()
        .collect();
    ReadyChecks {
        failures,
        already_retried,
        overdue,
        durable_flake,
    }
}

/// Pre-spawn classification (design §Q4 "pre-triage"): if every failure
/// has `conclusion ∈ {STARTUP_FAILURE, CANCELLED}` (engine-discernible
/// infra signals) the attempt is a `retrigger` — the engine doesn't
/// need to read the log, doesn't burn a fix-budget slot. Everything
/// else routes to `fix`, where the worker reads the log and (per the
/// reconciled 2026-05-17 design call) rebases onto base HEAD before
/// attempting any code change.
///
/// Pulled out as a free function so the unit tests can drive every
/// conclusion-set permutation without standing up a publisher / DB.
/// Returns `"retrigger"` or `"fix"` — the exact strings stored in
/// `ci_remediations.attempt_kind`.
pub fn classify_pre_triage(failures: &[RequiredCheckFailure]) -> &'static str {
    if failures.is_empty() {
        // Defensive: an empty failure set isn't an actionable trigger,
        // but the caller already filters on this — return `fix` so a
        // future caller that hands us an empty slice still produces a
        // budgeted attempt rather than silently retriggering.
        return "fix";
    }
    let all_infra = failures
        .iter()
        .all(|f| matches!(f.conclusion.as_str(), "STARTUP_FAILURE" | "CANCELLED"));
    if all_infra { "retrigger" } else { "fix" }
}
