//! The CI value a Navigator card reports to clients.

use boss_protocol::Task;

/// CI status for a card's CI badge: the state of the PR's own checks.
///
/// A failed merge queue build forces `ci_required_state` to `"fail"` so repair
/// and merge gating see it. The poller keeps the PR-head state beside the queue
/// failure in `ci_required_detail`, and the badge reports that one; the queue
/// failure is shown by the card's merge facts.
pub(crate) fn card_ci_status(task: &Task) -> String {
    task.ci_state
        .as_ref()
        .map(|state| state.state.as_str().to_owned())
        .or_else(|| pr_head_ci_state(task.ci_required_detail.as_deref()?))
        .or_else(|| task.ci_required_state.clone())
        .unwrap_or_default()
}

/// PR-head CI state recorded with a merge queue failure, if there is one.
fn pr_head_ci_state(detail: &str) -> Option<String> {
    let entries: Vec<serde_json::Value> = serde_json::from_str(detail).ok()?;
    entries
        .iter()
        .filter(|entry| entry["surface"] == "merge_queue")
        .find_map(|entry| entry["pr_head_ci_state"].as_str().filter(|state| !state.is_empty()))
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use boss_protocol::{Task, TaskKind, TaskStatus};

    use super::card_ci_status;

    fn failed_task(detail: &str) -> Task {
        Task::builder()
            .id("task-1")
            .product_id("prod-1")
            .name("Ship streaming")
            .description("")
            .created_at("1")
            .updated_at("1")
            .kind(TaskKind::Task)
            .status(TaskStatus::Active)
            .ci_required_state("fail")
            .ci_required_detail(detail)
            .build()
    }

    #[test]
    fn failing_pr_checks_report_fail() {
        let task = failed_task(r#"[{"name":"checks","conclusion":"FAILURE"}]"#);
        assert_eq!(card_ci_status(&task), "fail");
    }

    #[test]
    fn failed_queue_build_with_passing_pr_checks_reports_the_pr_checks() {
        let task = failed_task(
            r#"[{"name":"checks","state":"passed"},{"name":"merge-group","conclusion":"FAILURE","surface":"merge_queue","pr_head_ci_state":"success"}]"#,
        );
        assert_eq!(card_ci_status(&task), "success");
    }

    #[test]
    fn failed_queue_build_with_failing_pr_checks_reports_fail() {
        let task = failed_task(
            r#"[{"name":"checks","state":"failed"},{"name":"merge-group","conclusion":"FAILURE","surface":"merge_queue","pr_head_ci_state":"fail"}]"#,
        );
        assert_eq!(card_ci_status(&task), "fail");
    }
}
