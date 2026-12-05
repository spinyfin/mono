//! Owner-facing failure evidence for the progression give-up question.
//!
//! The card's Context and the "Why?" popover share this text. Technical run
//! ids stay in Details.

use super::{LadderReason, LadderRun};
use boss_engine_utils::iso8601::format_elapsed_ago;
use boss_engine_utils::string_clip::clip_to_bytes;
use boss_usage_report::{EndReasonInput, classify_end_reason, end_reason_code};

/// Shown when a failure path stored no diagnostic.
pub(super) const REASON_NOT_RECORDED: &str = "reason not recorded";

const EXCERPT_BYTES: usize = 140;

/// Latest implementation execution, when it ended unsuccessfully on the item.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct WorkFailure {
    pub status: String,
    pub error: Option<String>,
    pub abandon_reason: Option<String>,
    pub driver: Option<String>,
    pub model: Option<String>,
    pub at: Option<i64>,
    pub launch_failed: bool,
    pub started: bool,
    pub run_done_outcome: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FailureClass {
    Infra,
    Work,
    Unknown,
}

/// Collapse whitespace and clip to a short owner-facing excerpt.
pub(super) fn excerpt(text: Option<&str>) -> Option<String> {
    let flat = text
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|text| !text.is_empty())?;
    Some(clip_to_bytes(&flat, EXCERPT_BYTES))
}

fn recorded_error(error: Option<&str>, summary: Option<&str>) -> Option<String> {
    excerpt(error).or_else(|| excerpt(summary))
}

fn classify(
    status: &str,
    error: Option<&str>,
    outcome: Option<&str>,
    started: bool,
    launch_failed: bool,
    abandon_reason: Option<&str>,
) -> FailureClass {
    let end = classify_end_reason(
        EndReasonInput::builder()
            .execution_status(status)
            .maybe_run_done_outcome(outcome)
            .maybe_error_text(error)
            .maybe_abandon_reason(abandon_reason)
            .execution_started(started)
            .launch_failed(launch_failed)
            .build(),
    );
    if recorded_error(error, None).is_none()
        && outcome.map(str::trim).is_none_or(|value| value.is_empty())
        && matches!(
            end.value,
            end_reason_code::FAILED_OTHER
                | end_reason_code::ORPHANED_OTHER
                | end_reason_code::ABANDONED_OTHER
                | end_reason_code::CANCELLED_OTHER
        )
    {
        return FailureClass::Unknown;
    }
    match end.value {
        end_reason_code::FAILED_PANE_DEATH
        | end_reason_code::FAILED_DRIVER_ERROR
        | end_reason_code::FAILED_PROGRESSION_TIMEOUT
        | end_reason_code::FAILED_PRE_START
        | end_reason_code::FAILED_SPAWN_CONFIRMATION
        | end_reason_code::FAILED_BLOCKING_DIALOG
        | end_reason_code::FAILED_NUDGE_DELIVERY_FAILED
        | end_reason_code::FAILED_REMOTE_OUTPUT_COLLECTION => FailureClass::Infra,
        value if value.starts_with("orphaned:") => FailureClass::Infra,
        end_reason_code::FAILED_DECLARED_BLOCKED
        | end_reason_code::FAILED_DELIVERED_WITHOUT_PR
        | end_reason_code::FAILED_FOREIGN_PR_BINDING
        | end_reason_code::FAILED_MERGED_UNSUPPORTED_BASE
        | end_reason_code::FAILED_NUDGE_BREAKER
        | end_reason_code::COMPLETED_BLOCKED => FailureClass::Work,
        _ => FailureClass::Unknown,
    }
}

fn lower_error(error: Option<&str>) -> String {
    error.unwrap_or("").to_ascii_lowercase()
}

/// Short owner-facing label for one recorded end.
pub(super) fn owner_label(
    status: &str,
    error: Option<&str>,
    outcome: Option<&str>,
    started: bool,
    launch_failed: bool,
    abandon_reason: Option<&str>,
) -> &'static str {
    let end = classify_end_reason(
        EndReasonInput::builder()
            .execution_status(status)
            .maybe_run_done_outcome(outcome)
            .maybe_error_text(error)
            .maybe_abandon_reason(abandon_reason)
            .execution_started(started)
            .launch_failed(launch_failed)
            .build(),
    );
    match end.value {
        end_reason_code::FAILED_DRIVER_ERROR => {
            let lower = lower_error(error);
            if lower.contains("quota") || lower.contains("rate limit") || lower.contains("provider limit") {
                "quota/provider limit"
            } else {
                "driver refusal"
            }
        }
        end_reason_code::FAILED_PROGRESSION_TIMEOUT | end_reason_code::ORPHANED_DRIVER_START_TIMEOUT => "timed out",
        end_reason_code::FAILED_PANE_DEATH
        | end_reason_code::ORPHANED_PANE_DEATH
        | end_reason_code::ORPHANED_TMUX_PANE_DEAD
        | end_reason_code::ORPHANED_DEAD_PID => "crashed (pane died)",
        end_reason_code::ORPHANED_STALE_WORKER_AUTO_REAP | end_reason_code::ORPHANED_STALE_WORKER_RECONCILE => {
            "stale-worker reap"
        }
        end_reason_code::FAILED_PRE_START | end_reason_code::FAILED_SPAWN_CONFIRMATION => "spawn failure",
        end_reason_code::FAILED_DECLARED_BLOCKED => "declared it could not complete",
        end_reason_code::FAILED_DELIVERED_WITHOUT_PR => "delivered without a pull request",
        end_reason_code::FAILED_NUDGE_BREAKER => "nudge loop bounded",
        end_reason_code::FAILED_NO_DISPOSITION => "no disposition",
        _ if recorded_error(error, None).is_none() => REASON_NOT_RECORDED,
        _ => end.label,
    }
}

fn when_phrase(at: Option<i64>, now: i64) -> Option<String> {
    let at = at.filter(|value| *value > 0)?;
    format_elapsed_ago(at, now)
}

fn driver_model(driver: Option<&str>, model: Option<&str>) -> Option<String> {
    match (
        driver.map(str::trim).filter(|value| !value.is_empty()),
        model.map(str::trim).filter(|value| !value.is_empty()),
    ) {
        (Some(driver), Some(model)) => Some(format!("{driver} / {model}")),
        (Some(driver), None) => Some(driver.to_owned()),
        (None, Some(model)) => Some(model.to_owned()),
        (None, None) => None,
    }
}

fn parenthetical(parts: &[String]) -> String {
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    }
}

fn reason_tail(label: &str, error: Option<&str>, summary: Option<&str>) -> String {
    if label == REASON_NOT_RECORDED {
        return String::new();
    }
    if label.starts_with("ended ") {
        return match recorded_error(summary, error) {
            Some(text) => format!(": {text}"),
            None => String::new(),
        };
    }
    match recorded_error(error, summary) {
        Some(text) => format!(": {text}"),
        None => format!(": {REASON_NOT_RECORDED}"),
    }
}

/// One line for the last implementation run. Never includes an execution id.
pub(super) fn work_line(failure: &WorkFailure, now: i64) -> String {
    let label = owner_label(
        &failure.status,
        failure.error.as_deref(),
        failure.run_done_outcome.as_deref(),
        failure.started,
        failure.launch_failed,
        failure.abandon_reason.as_deref(),
    );
    let mut parts = Vec::new();
    if let Some(agent) = driver_model(failure.driver.as_deref(), failure.model.as_deref()) {
        parts.push(agent);
    }
    if let Some(when) = when_phrase(failure.at, now) {
        parts.push(when);
    }
    format!(
        "Last work run: {label}{}{}",
        parenthetical(&parts),
        reason_tail(label, failure.error.as_deref(), None)
    )
}

fn attempt_label(run: &LadderRun) -> String {
    if run.status == "completed" {
        return match run.disposition {
            Some(disposition) => format!("ended {disposition}"),
            None => "ended completed".into(),
        };
    }
    owner_label(
        &run.status,
        run.error.as_deref(),
        None,
        !run.launch_failed,
        run.launch_failed,
        run.abandon_reason.as_deref(),
    )
    .into()
}

fn attempt_at(run: &LadderRun) -> Option<i64> {
    run.finished_at.or(Some(run.created_at).filter(|value| *value > 0))
}

/// One progression attempt, without an execution id (card Context).
fn attempt_context_clause(index: usize, run: &LadderRun, now: i64) -> String {
    let label = attempt_label(run);
    let mut parts = Vec::new();
    if let Some(agent) = driver_model(run.driver.as_deref(), run.model.as_deref()) {
        parts.push(agent);
    }
    if let Some(when) = when_phrase(attempt_at(run), now) {
        parts.push(when);
    }
    format!(
        "{index} {label}{}{}",
        parenthetical(&parts),
        reason_tail(&label, run.error.as_deref(), run.summary.as_deref())
    )
}

/// One progression attempt, with the execution id (Details only).
pub(super) fn attempt_detail_line(run: &LadderRun) -> String {
    let label = attempt_label(run);
    format!(
        "- run {} {label}{}",
        run.execution_id,
        reason_tail(&label, run.error.as_deref(), run.summary.as_deref())
    )
}

fn timed_out(run: &LadderRun) -> bool {
    attempt_label(run) == "timed out"
}

fn crashed(run: &LadderRun) -> bool {
    let label = attempt_label(run);
    label.starts_with("crashed") || label == "stale-worker reap"
}

/// Opener for the infrastructure-failure rung, specific when the two runs agree.
pub(super) fn infrastructure_opener(runs: &[LadderRun]) -> String {
    let how = if !runs.is_empty() && runs.iter().all(timed_out) {
        "timed out twice in a row"
    } else if !runs.is_empty() && runs.iter().all(crashed) {
        "crashed twice in a row"
    } else {
        "crashed or timed out twice in a row"
    };
    format!("Boss's progression agent {how} while looking at this item, so Boss has stopped trying on its own.")
}

fn class_of_run(run: &LadderRun) -> FailureClass {
    if run.status == "completed" {
        return FailureClass::Unknown;
    }
    classify(
        &run.status,
        run.error.as_deref(),
        None,
        !run.launch_failed,
        run.launch_failed,
        run.abandon_reason.as_deref(),
    )
}

fn class_of_work(failure: &WorkFailure) -> FailureClass {
    classify(
        &failure.status,
        failure.error.as_deref(),
        failure.run_done_outcome.as_deref(),
        failure.started,
        failure.launch_failed,
        failure.abandon_reason.as_deref(),
    )
}

/// Keep trying when the recorded failures are infrastructure, not the work.
pub(super) fn recommend_keep_trying(reason: LadderReason, work: Option<&WorkFailure>, runs: &[LadderRun]) -> bool {
    match reason {
        LadderReason::NetworkRetryBudget | LadderReason::InfrastructureFailure => true,
        LadderReason::WorkerFailedCap => match work.map(class_of_work) {
            Some(FailureClass::Infra) => true,
            Some(FailureClass::Work) | Some(FailureClass::Unknown) | None => false,
        },
        LadderReason::LadderExhausted | LadderReason::NoActionStreak => {
            let infra = work.map(class_of_work) == Some(FailureClass::Infra)
                || runs.iter().any(|run| class_of_run(run) == FailureClass::Infra);
            let work_hard = work.map(class_of_work) == Some(FailureClass::Work)
                || runs.iter().any(|run| class_of_run(run) == FailureClass::Work);
            infra && !work_hard
        }
    }
}

/// Card Context / Why? body: no execution ids.
pub(super) fn context_evidence(work: Option<&WorkFailure>, show_work: bool, runs: &[LadderRun], now: i64) -> String {
    let mut lines = Vec::new();
    if show_work {
        match work {
            Some(failure) => lines.push(work_line(failure, now)),
            None => lines.push("Last work run: no current implementation failure recorded".into()),
        }
    }
    if !runs.is_empty() {
        let clauses = runs
            .iter()
            .enumerate()
            .map(|(index, run)| attempt_context_clause(index + 1, run, now))
            .collect::<Vec<_>>();
        lines.push(format!("Progression: {}.", clauses.join("; ")));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::ProgressionDisposition;

    fn run(status: &str, error: Option<&str>) -> LadderRun {
        LadderRun::builder()
            .execution_id("exec_hidden")
            .status(status)
            .maybe_error(error.map(str::to_owned))
            .created_at(1_700_000_000)
            .finished_at(1_700_000_000)
            .build()
    }

    #[test]
    fn driver_refusal_and_quota_labels() {
        assert_eq!(
            owner_label("failed", Some("turn.failed: model refused"), None, true, false, None),
            "driver refusal"
        );
        assert_eq!(
            owner_label(
                "failed",
                Some("agy quota exhausted: Individual quota reached. Resets in 52h"),
                None,
                true,
                false,
                None
            ),
            "quota/provider limit"
        );
    }

    #[test]
    fn timeout_and_unrecorded_labels() {
        assert_eq!(
            owner_label(
                "failed",
                Some("progression-run-timeout: elapsed 1800s (limit 1800s)"),
                None,
                true,
                false,
                None
            ),
            "timed out"
        );
        assert_eq!(
            owner_label("failed", None, None, true, false, None),
            REASON_NOT_RECORDED
        );
        assert_eq!(
            owner_label("orphaned", Some("the pane died"), None, true, false, None),
            "crashed (pane died)"
        );
    }

    #[test]
    fn work_line_omits_execution_ids_and_names_the_agent() {
        let line = work_line(
            &WorkFailure {
                abandon_reason: None,
                status: "failed".into(),
                error: Some("claude quota exhausted: Individual quota reached".into()),
                driver: Some("claude".into()),
                model: Some("claude-opus".into()),
                at: Some(1_700_000_000),
                launch_failed: false,
                started: true,
                run_done_outcome: None,
            },
            1_700_007_200,
        );
        assert!(line.contains("quota/provider limit"), "{line}");
        assert!(line.contains("claude / claude-opus"), "{line}");
        assert!(line.contains("Individual quota reached"), "{line}");
        assert!(!line.contains("exec_"), "{line}");
        assert!(line.contains("2 hours ago"), "{line}");
    }

    #[test]
    fn unrecorded_work_and_attempts_say_so() {
        let work = WorkFailure {
            abandon_reason: None,
            status: "failed".into(),
            error: None,
            driver: None,
            model: None,
            at: None,
            launch_failed: false,
            started: true,
            run_done_outcome: None,
        };
        let line = work_line(&work, 0);
        assert!(line.contains(REASON_NOT_RECORDED), "{line}");
        let text = context_evidence(Some(&work), true, &[run("failed", None), run("failed", None)], 0);
        assert!(text.contains(REASON_NOT_RECORDED), "{text}");
        assert!(!text.contains("exec_"), "{text}");
    }

    #[test]
    fn infrastructure_opener_names_timeout_or_crash() {
        let timed = run("failed", Some("progression-run-timeout: elapsed 1800s (limit 1800s)"));
        assert!(infrastructure_opener(&[timed.clone(), timed]).contains("timed out twice"));
        let crashed = run("orphaned", Some("the pane died"));
        assert!(infrastructure_opener(&[crashed.clone(), crashed]).contains("crashed twice"));
        assert!(
            infrastructure_opener(&[
                run("failed", Some("progression-run-timeout: elapsed 1s (limit 1s)")),
                run("orphaned", Some("the pane died")),
            ])
            .contains("crashed or timed out twice")
        );
    }

    #[test]
    fn keep_trying_follows_infra_not_work() {
        let quota = WorkFailure {
            abandon_reason: None,
            status: "failed".into(),
            error: Some("agy quota exhausted".into()),
            driver: Some("agy".into()),
            model: None,
            at: None,
            launch_failed: false,
            started: true,
            run_done_outcome: None,
        };
        let blocked = WorkFailure {
            abandon_reason: None,
            status: "failed".into(),
            error: Some("worker declared it could not complete".into()),
            driver: None,
            model: None,
            at: None,
            launch_failed: false,
            started: true,
            run_done_outcome: Some("blocked".into()),
        };
        let timeout = run("failed", Some("progression-run-timeout: elapsed 1800s (limit 1800s)"));
        assert!(recommend_keep_trying(
            LadderReason::InfrastructureFailure,
            Some(&blocked),
            &[timeout.clone(), timeout.clone()]
        ));
        assert!(recommend_keep_trying(LadderReason::WorkerFailedCap, Some(&quota), &[]));
        assert!(!recommend_keep_trying(
            LadderReason::WorkerFailedCap,
            Some(&blocked),
            &[]
        ));
        let progressed = LadderRun::builder()
            .execution_id("exec_x")
            .status("completed")
            .disposition(ProgressionDisposition::Progressed)
            .created_at(1)
            .build();
        assert!(!recommend_keep_trying(
            LadderReason::LadderExhausted,
            None,
            &[progressed]
        ));
    }
    #[test]
    fn completed_administrative_attempts_do_not_make_infra_work_hard() {
        let quota = WorkFailure::builder()
            .status("failed")
            .error("agy quota exhausted")
            .started(true)
            .launch_failed(false)
            .build();
        for (reason, disposition, count) in [
            (LadderReason::LadderExhausted, ProgressionDisposition::Progressed, 2),
            (LadderReason::NoActionStreak, ProgressionDisposition::NoAction, 3),
        ] {
            let attempt = LadderRun::builder()
                .execution_id("exec_admin")
                .status("completed")
                .disposition(disposition)
                .created_at(1)
                .build();
            assert!(recommend_keep_trying(reason, Some(&quota), &vec![attempt; count]));
        }
    }

    #[test]
    fn declared_blocked_takes_precedence_over_infra_words() {
        let error = Some("cannot spawn the service because its configuration needs a decision; quota mentioned");
        assert_eq!(
            owner_label("failed", error, Some("blocked"), true, false, None),
            "declared it could not complete"
        );
        assert_eq!(
            classify("failed", error, Some("blocked"), true, false, None),
            FailureClass::Work
        );
    }
}
