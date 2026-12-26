//! Per-check worker retry receipts must not affect unrelated failing checks.
use crate::RequiredCheckFailure;
use crate::ci_watch::encode_failed_checks;
use boss_work_db::WorkDb;

pub(crate) struct ReadyChecks {
    pub failures: Vec<RequiredCheckFailure>,
    pub already_retried: bool,
    pub overdue: bool,
}

pub(crate) fn checks_ready_for_repair(
    work_db: &WorkDb,
    work_item_id: &str,
    head_sha: &str,
    failures: &[RequiredCheckFailure],
    durable_flake: bool,
) -> ReadyChecks {
    let repair_after_retry = work_db.ci_retry_requires_repair_enabled().unwrap_or(true);
    let mut already_retried = false;
    let mut overdue = false;
    let failures: Vec<_> = failures
        .iter()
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
    }
}
