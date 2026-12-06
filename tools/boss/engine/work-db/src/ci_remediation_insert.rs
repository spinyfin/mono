use super::*;

pub(crate) enum CiRemediationInsertKind<'a> {
    Automatic,
    Granted {
        failure_check: &'a str,
        operator_note: Option<&'a str>,
    },
}

fn automatic_failure_check(failure_kind: &str, attempt_kind: &str, failed_checks: &str) -> String {
    if failure_kind == "pr_branch_ci" && attempt_kind == "fix" {
        if let Ok(serde_json::Value::Array(entries)) = serde_json::from_str(failed_checks) {
            return entries
                .first()
                .and_then(|entry| entry.get("name"))
                .and_then(|name| name.as_str())
                .unwrap_or("")
                .to_owned();
        }
    }
    String::new()
}

/// Shared `ci_remediations` insert + flaky-retrigger signal clear used by
/// automatic and human-granted writers so column lists cannot diverge.
pub(crate) fn insert_ci_remediation_row(
    tx: &rusqlite::Transaction<'_>,
    input: &CiRemediationInsertInput,
    queue_base_sha: Option<&str>,
    kind: CiRemediationInsertKind<'_>,
) -> Result<Option<CiRemediation>> {
    let id = next_id("cir");
    let now = now_string();
    let automatic_check = automatic_failure_check(&input.failure_kind, &input.attempt_kind, &input.failed_checks);
    let (or_ignore, failure_check, human_granted, operator_note): (&str, &str, i64, Option<&str>) = match &kind {
        CiRemediationInsertKind::Automatic => ("OR IGNORE", automatic_check.as_str(), 0, None),
        CiRemediationInsertKind::Granted {
            failure_check,
            operator_note,
        } => ("", failure_check, 1, *operator_note),
    };
    let sql = format!(
        "INSERT {or_ignore} INTO ci_remediations
            (id, product_id, work_item_id, pr_url, pr_number,
             head_branch, head_sha_at_trigger, attempt_kind,
             consumes_budget, failed_checks, status, created_at,
             failure_kind, before_commit_sha, queue_base_sha, failure_check, failure_detail,
             human_granted, operator_note)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'pending', ?11, ?12, ?13, ?14, ?15,
            '{{\"ok\":false,\"reason\":\"not_gathered_on_path\"}}', ?16, ?17)"
    );
    let rows = tx.execute(
        &sql,
        params![
            id,
            input.product_id,
            input.work_item_id,
            input.pr_url,
            input.pr_number,
            input.head_branch,
            input.head_sha_at_trigger,
            input.attempt_kind,
            input.consumes_budget,
            input.failed_checks,
            now,
            input.failure_kind,
            input.before_commit_sha,
            queue_base_sha,
            failure_check,
            human_granted,
            operator_note,
        ],
    )?;
    if rows == 0 {
        return Ok(None);
    }
    tx.execute(
        "UPDATE task_blocked_signals
            SET cleared_at = ?2
          WHERE work_item_id = ?1
            AND reason = ?3
            AND cleared_at IS NULL",
        params![
            input.work_item_id,
            now,
            boss_protocol::BLOCKED_REASON_CI_FLAKY_RETRIGGERED
        ],
    )?;
    query_ci_remediation(tx, &id)?
        .with_context(|| format!("unknown ci_remediation after insert: {id}"))
        .map(Some)
}
