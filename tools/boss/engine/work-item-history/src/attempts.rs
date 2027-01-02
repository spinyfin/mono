//! Attempt grouping and recorded-outcome titles for work-item history.
//!
//! Numbered from `work_executions`, per work item and execution kind, for kinds
//! whose executions are successive attempts (see [`is_successive_kind`]). An
//! execution counts only if it has a run or a visible event, so one cancelled
//! before launch takes no number. Titles and metadata use only recorded columns and stale-reap
//! guardrail fields — never transcript text.

use std::collections::{BTreeMap, HashMap, HashSet};

use boss_engine_storage_values::work_item_history::{
    HistoryExecutionRecord, HistoryRunRecord, WorkItemHistorySnapshot,
};
use boss_protocol::{ExecutionKind, WorkItemHistoryEvent, WorkItemHistoryEventKind, WorkItemHistoryLinkKind};
use serde_json::{Value, json};

use crate::{
    NormalizedTimestamp, format_duration, human_execution_kind, humanize_code, parse_timestamp, truncate_inline,
};

/// Include last-activity when it lags the recorded end by at least this long.
const MATERIAL_LAST_ACTIVITY_SECS: i64 = 60;

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct AttemptStory {
    execution_id: String,
    /// The execution's latest run. An execution gains a run each time it is
    /// deferred or refused and dispatched again; only this one ends it.
    final_run_id: Option<String>,
    /// Each run's own error or summary, keyed by run id.
    run_details: HashMap<String, String>,
    /// Appended to the final run's detail.
    last_error: Option<String>,
    number: Option<u32>,
    label: String,
    outcome: AttemptOutcomeRecord,
    window: AttemptWindow,
}

struct AttemptOutcomeRecord {
    status: String,
    cause: String,
    last_activity: Option<NormalizedTimestamp>,
    predecessor_number: Option<u32>,
    predecessor_outcome: Option<String>,
}

struct AttemptWindow {
    pr_url: Option<String>,
    start_epoch_s: Option<i64>,
    finish_epoch_s: Option<i64>,
}

/// Stamp attempt metadata, rewrite finish titles from recorded outcomes (the
/// execution's on its final run, each earlier run's own otherwise), and
/// attribute PR events that match a producing execution's recorded `pr_url`.
pub(crate) fn apply_attempt_story(events: &mut [WorkItemHistoryEvent], snapshot: &WorkItemHistorySnapshot) {
    let attempts = number_attempts(snapshot, events);
    if attempts.is_empty() {
        return;
    }
    for event in events.iter_mut() {
        if let Some(id) = event
            .metadata
            .get("execution_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            if let Some(attempt) = attempts.get(id) {
                stamp_attempt(event, attempt, None);
            }
            continue;
        }
        if matches!(
            event.kind,
            WorkItemHistoryEventKind::PrOpened
                | WorkItemHistoryEventKind::PrDrafted
                | WorkItemHistoryEventKind::PrHeadUpdated
                | WorkItemHistoryEventKind::PrMerged
        ) && let Some(attempt) = attribute_pr_event(event, &attempts)
        {
            stamp_attempt(event, attempt, Some("pr_url"));
        }
    }
}

/// Whether executions of `kind` on one work item are successive attempts at the
/// same job. Parallel reviewers and independent one-off agents are not, so they
/// are never numbered or titled as retries of each other.
fn is_successive_kind(kind: &ExecutionKind) -> bool {
    match kind {
        ExecutionKind::ChoreImplementation
        | ExecutionKind::CiRemediation
        | ExecutionKind::ConflictResolution
        | ExecutionKind::InvestigationImplementation
        | ExecutionKind::ProductDesign
        | ExecutionKind::ProjectDesign
        // At most one is live per item; each follows the last on the same stuck item.
        | ExecutionKind::Progression
        | ExecutionKind::RevisionImplementation
        | ExecutionKind::TaskImplementation => true,
        ExecutionKind::AnswerAgent
        | ExecutionKind::AutomationTriage
        | ExecutionKind::PrReview
        | ExecutionKind::PrReviewGuide => false,
    }
}

fn attempt_noun(kind: &str, parsed: Option<&ExecutionKind>, number: u32) -> String {
    match parsed {
        Some(
            ExecutionKind::ChoreImplementation
            | ExecutionKind::RevisionImplementation
            | ExecutionKind::TaskImplementation,
        ) => format!("Attempt {number}"),
        _ => format!("{} {number}", capitalize_first(&human_execution_kind(kind))),
    }
}

fn number_attempts(
    snapshot: &WorkItemHistorySnapshot,
    events: &[WorkItemHistoryEvent],
) -> HashMap<String, AttemptStory> {
    let mut visible_execs: HashSet<&str> = HashSet::new();
    for run in &snapshot.runs {
        visible_execs.insert(run.execution_id.as_str());
    }
    for event in events {
        if let Some(id) = event.metadata.get("execution_id").and_then(Value::as_str)
            && !id.is_empty()
        {
            visible_execs.insert(id);
        }
    }
    let mut revision_prefixes: HashMap<&str, String> = HashMap::new();
    for (idx, rev) in snapshot.revisions.iter().enumerate() {
        if rev.id == snapshot.root.id {
            continue;
        }
        let prefix = if let Some(short_id) = rev.short_id {
            format!("Revision #{short_id}")
        } else if !rev.name.trim().is_empty() {
            format!("Revision ({})", truncate_inline(rev.name.trim(), 40))
        } else {
            format!("Revision {}", idx + 1)
        };
        revision_prefixes.insert(rev.id.as_str(), prefix);
    }
    let mut by_kind: BTreeMap<(&str, &str), Vec<&HistoryExecutionRecord>> = BTreeMap::new();
    for exec in &snapshot.executions {
        by_kind
            .entry((exec.work_item_id.as_str(), exec.kind.as_str()))
            .or_default()
            .push(exec);
    }
    let mut out = HashMap::new();
    for ((work_item, kind), execs) in by_kind {
        let parsed_kind = kind.parse::<ExecutionKind>().ok();
        let is_sequential_kind = parsed_kind.as_ref().is_some_and(is_successive_kind);
        let visible_count = execs
            .iter()
            .filter(|exec| visible_execs.contains(exec.id.as_str()))
            .count();
        let show_labels = is_sequential_kind && visible_count > 1;
        let mut attempt_counter: u32 = 0;
        let mut predecessor: Option<(u32, String, bool, Option<String>)> = None;
        for exec in execs {
            let mut runs = snapshot.runs.iter().filter(|run| run.execution_id == exec.id);
            let final_run = runs.next_back();
            let has_earlier_runs = runs.next().is_some();
            let outcome = recorded_outcome(exec, final_run);
            // `last_error` survives a redispatch, so after a successful retry it
            // still describes why an earlier run stopped.
            let stale_error = has_earlier_runs && matches!(outcome.as_str(), "completed" | "succeeded");
            let stale_reaped = exec.stale_reap_path.is_some() || exec.stale_reap_threshold_secs.is_some();
            let (number, label, predecessor_number, predecessor_outcome) =
                if is_sequential_kind && visible_execs.contains(exec.id.as_str()) {
                    attempt_counter += 1;
                    let num = attempt_counter;
                    let noun = attempt_noun(kind, parsed_kind.as_ref(), num);
                    let noun = match revision_prefixes.get(work_item) {
                        Some(prefix) => format!("{prefix} · {noun}"),
                        None => noun,
                    };
                    let retry = predecessor
                        .as_ref()
                        .and_then(|(prev_n, prev_outcome, prev_stale, prev_cause)| {
                            retry_clause(*prev_n, prev_outcome, *prev_stale, prev_cause.as_deref())
                        });
                    let label = match (show_labels || retry.is_some(), retry) {
                        (true, Some(clause)) => format!("{noun} — {clause}"),
                        (true, None) => noun,
                        (false, _) => String::new(),
                    };
                    let prev_number = predecessor.as_ref().map(|(n, _, _, _)| *n);
                    let prev_outcome = predecessor.as_ref().map(|(_, o, _, _)| o.clone());
                    predecessor = Some((num, outcome.clone(), stale_reaped, exec.terminal_cause.clone()));
                    (Some(num), label, prev_number, prev_outcome)
                } else {
                    (None, String::new(), None, None)
                };
            let started = exec.started_at.as_deref().and_then(parse_timestamp).map(|t| t.epoch_s);
            let created = parse_timestamp(&exec.created_at).map(|t| t.epoch_s);
            let run_details = snapshot
                .runs
                .iter()
                .filter(|run| run.execution_id == exec.id)
                .filter_map(|run| Some((run.id.clone(), own_detail(run)?)))
                .collect();
            let story = AttemptStory::builder()
                .execution_id(exec.id.clone())
                .maybe_final_run_id(final_run.map(|run| run.id.clone()))
                .run_details(run_details)
                .maybe_last_error(exec.last_error.clone().filter(|err| !stale_error && !err.is_empty()))
                .maybe_number(number)
                .label(label)
                .outcome(AttemptOutcomeRecord {
                    status: outcome.clone(),
                    cause: outcome_cause(exec, final_run, &outcome),
                    last_activity: last_activity(exec, final_run),
                    predecessor_number,
                    predecessor_outcome,
                })
                .window(AttemptWindow {
                    pr_url: exec.pr_url.clone().filter(|url| !url.is_empty()),
                    start_epoch_s: started.or(created),
                    finish_epoch_s: exec.finished_at.as_deref().and_then(parse_timestamp).map(|t| t.epoch_s),
                })
                .build();
            out.insert(exec.id.clone(), story);
        }
    }
    out
}

fn capitalize_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn stamp_attempt(event: &mut WorkItemHistoryEvent, attempt: &AttemptStory, attributed_via: Option<&str>) {
    if let Some(number) = attempt.number {
        event.metadata.insert("attempt_number".into(), json!(number));
    }
    event
        .metadata
        .insert("execution_id".into(), json!(attempt.execution_id));
    if !attempt.label.is_empty() {
        event.metadata.insert("attempt_label".into(), json!(attempt.label));
    }
    if let Some(via) = attributed_via {
        event.metadata.insert("execution_attributed_via".into(), json!(via));
    }
    if let Some(prev) = attempt.outcome.predecessor_number {
        event.metadata.insert("predecessor_attempt".into(), json!(prev));
    }
    if let Some(prev_outcome) = &attempt.outcome.predecessor_outcome {
        event.metadata.insert("predecessor_outcome".into(), json!(prev_outcome));
    }
    if event.kind != WorkItemHistoryEventKind::RunFinished {
        return;
    }
    let run_id = event.metadata.get("run_id").and_then(Value::as_str);
    let own = run_id.and_then(|id| attempt.run_details.get(id)).cloned();
    if run_id != attempt.final_run_id.as_deref() {
        event.detail = own;
        restate_earlier_run(event);
        return;
    }
    event.detail = match (own, attempt.last_error.clone()) {
        (Some(base), Some(err)) if !base.contains(&err) => Some(format!("{base}\n{err}")),
        (base, err) => base.or(err),
    };
    event.outcome = Some(attempt.outcome.status.clone());
    event
        .metadata
        .insert("outcome_cause".into(), json!(attempt.outcome.cause));
    if let Some(last) = material_last_activity(attempt, event.occurred_at_epoch_s) {
        event
            .metadata
            .insert("last_activity_epoch_s".into(), json!(last.epoch_s));
        event
            .metadata
            .insert("last_activity_rfc3339".into(), json!(last.rfc3339));
    }
    set_finish_title(event, &attempt.outcome.cause);
}

/// A run the execution continued past reports its own status and error, not the
/// execution-level result.
fn restate_earlier_run(event: &mut WorkItemHistoryEvent) {
    event.metadata.remove("run_done_outcome");
    event.metadata.remove("terminal_cause");
    let status = event
        .metadata
        .get("run_status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    set_finish_title(event, &humanize_code(&status));
    event.outcome = Some(status);
}

fn own_detail(run: &HistoryRunRecord) -> Option<String> {
    let non_empty = |text: &Option<String>| text.clone().filter(|s| !s.is_empty());
    non_empty(&run.error_text).or_else(|| non_empty(&run.result_summary))
}

fn set_finish_title(event: &mut WorkItemHistoryEvent, result: &str) {
    let duration_suffix = event
        .duration_secs
        .map(|d| format!(", {}", format_duration(d)))
        .unwrap_or_default();
    let driver = event.actor.as_deref().filter(|s| !s.is_empty()).unwrap_or("Worker");
    let kind_label = event
        .metadata
        .get("execution_kind")
        .and_then(Value::as_str)
        .map(human_execution_kind)
        .unwrap_or_else(|| "run".to_owned());
    event.title = format!("{driver} {kind_label} run finished ({result}{duration_suffix})");
}

fn attribute_pr_event<'a>(
    event: &WorkItemHistoryEvent,
    attempts: &'a HashMap<String, AttemptStory>,
) -> Option<&'a AttemptStory> {
    let url = pr_url_from_event(event)?;
    let matching: Vec<&AttemptStory> = attempts
        .values()
        .filter(|attempt| attempt.window.pr_url.as_deref() == Some(url))
        .collect();
    match matching.as_slice() {
        [one] => Some(*one),
        many if !many.is_empty() => {
            let epoch = event.occurred_at_epoch_s?;
            let overlapping: Vec<&AttemptStory> = many
                .iter()
                .copied()
                .filter(|attempt| time_overlaps(attempt, epoch))
                .collect();
            match overlapping.as_slice() {
                [one] => Some(*one),
                _ => None,
            }
        }
        _ => None,
    }
}

fn pr_url_from_event(event: &WorkItemHistoryEvent) -> Option<&str> {
    event
        .metadata
        .get("pr_url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .or_else(|| {
            event
                .links
                .iter()
                .find(|link| link.kind == WorkItemHistoryLinkKind::PullRequest)
                .map(|link| link.target.as_str())
                .filter(|url| !url.is_empty())
        })
}

fn time_overlaps(attempt: &AttemptStory, epoch: i64) -> bool {
    let Some(start) = attempt.window.start_epoch_s else {
        return false;
    };
    let end = attempt.window.finish_epoch_s.unwrap_or(i64::MAX);
    epoch >= start && epoch <= end
}

fn recorded_outcome(exec: &HistoryExecutionRecord, final_run: Option<&HistoryRunRecord>) -> String {
    if is_terminal_status(&exec.status) {
        return exec.status.clone();
    }
    final_run
        .filter(|run| is_terminal_status(&run.status) || run.finished_at.is_some())
        .map(|run| run.status.clone())
        .filter(|status| !status.is_empty())
        .unwrap_or_else(|| exec.status.clone())
}

fn is_terminal_status(status: &str) -> bool {
    matches!(
        status,
        "completed" | "succeeded" | "failed" | "cancelled" | "abandoned" | "orphaned" | "timed_out" | "error"
    )
}

fn is_unsuccessful(status: &str) -> bool {
    matches!(
        status,
        "failed" | "cancelled" | "abandoned" | "orphaned" | "timed_out" | "error"
    )
}

fn retry_clause(
    prev_number: u32,
    prev_outcome: &str,
    prev_stale: bool,
    prev_terminal_cause: Option<&str>,
) -> Option<String> {
    if !is_unsuccessful(prev_outcome) && !prev_stale {
        return None;
    }
    let what = if prev_stale {
        "was reaped"
    } else if prev_terminal_cause == Some(boss_protocol::TERMINAL_CAUSE_AWAITING_OWNER_ANSWER) {
        "was waiting for an answer"
    } else {
        match prev_outcome {
            "failed" | "error" => "failed",
            "cancelled" => "was cancelled",
            "abandoned" => "was abandoned",
            "orphaned" => "was orphaned",
            "timed_out" => "timed out",
            other => return Some(format!("retry after attempt {prev_number} {}", humanize_code(other))),
        }
    };
    Some(format!("retry after attempt {prev_number} {what}"))
}

fn recorded_error_reason(exec: &HistoryExecutionRecord, final_run: Option<&HistoryRunRecord>) -> Option<String> {
    let raw = final_run
        .and_then(|run| run.error_text.as_deref())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| exec.last_error.as_deref().filter(|s| !s.trim().is_empty()))?;
    let single_line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.is_empty() {
        return None;
    }
    Some(truncate_inline(&single_line, 80))
}

fn outcome_cause(exec: &HistoryExecutionRecord, final_run: Option<&HistoryRunRecord>, outcome: &str) -> String {
    match outcome {
        "orphaned" => orphaned_cause(exec, final_run),
        "failed" | "error" => match exec.terminal_cause.as_deref().filter(|s| !s.is_empty()) {
            Some(boss_protocol::TERMINAL_CAUSE_AWAITING_OWNER_ANSWER) => "awaiting owner answer".to_owned(),
            Some(cause) => format!("failed ({})", humanize_code(cause)),
            None => match recorded_error_reason(exec, final_run) {
                Some(reason) => format!("failed ({reason})"),
                None => "failed".to_owned(),
            },
        },
        "cancelled" => "cancelled".to_owned(),
        "abandoned" => "abandoned".to_owned(),
        "timed_out" => "timed out".to_owned(),
        "completed" | "succeeded" | "delivered" => "completed".to_owned(),
        other => humanize_code(other),
    }
}

fn orphaned_cause(exec: &HistoryExecutionRecord, final_run: Option<&HistoryRunRecord>) -> String {
    let idle = exec
        .stale_reap_threshold_secs
        .filter(|secs| *secs > 0)
        .map(|secs| format!("idle >{}", format_duration(secs)));
    let reaped = (exec.stale_reap_path.is_some() || idle.is_some()).then_some("reaped as stale");
    match (idle, reaped) {
        (Some(idle), Some(reaped)) => format!("orphaned ({idle}, {reaped})"),
        (None, Some(reaped)) => format!("orphaned ({reaped})"),
        _ => match recorded_error_reason(exec, final_run) {
            Some(reason) => format!("orphaned ({reason})"),
            None => "orphaned".to_owned(),
        },
    }
}

fn last_activity(exec: &HistoryExecutionRecord, final_run: Option<&HistoryRunRecord>) -> Option<NormalizedTimestamp> {
    let mut best = exec.stale_reap_last_progress_at.as_deref().and_then(parse_timestamp);
    if let Some(ts) = final_run
        .and_then(|run| run.semantic_progress_at.as_deref())
        .and_then(parse_timestamp)
        && best.as_ref().is_none_or(|cur| ts.epoch_s > cur.epoch_s)
    {
        best = Some(ts);
    }
    best
}

fn material_last_activity(attempt: &AttemptStory, finished_epoch_s: Option<i64>) -> Option<&NormalizedTimestamp> {
    let last = attempt.outcome.last_activity.as_ref()?;
    let finished = finished_epoch_s?;
    let lag = finished.checked_sub(last.epoch_s)?;
    (lag >= MATERIAL_LAST_ACTIVITY_SECS).then_some(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_engine_storage_values::work_item_history::HistoryTaskRecord;
    use boss_protocol::WorkItemHistoryLink;

    fn root() -> HistoryTaskRecord {
        HistoryTaskRecord::builder()
            .id("wrk_root")
            .name("Ship timeline")
            .kind("chore")
            .status("in_review")
            .created_at("1790000000")
            .updated_at("1790000000")
            .created_via("cli")
            .build()
    }

    fn exec(id: &str, status: &str, created: &str, started: &str, finished: Option<&str>) -> HistoryExecutionRecord {
        HistoryExecutionRecord::builder()
            .id(id)
            .work_item_id("wrk_root")
            .kind("chore_implementation")
            .status(status)
            .driver("codex")
            .created_at(created)
            .started_at(started)
            .maybe_finished_at(finished)
            .build()
    }

    fn run(
        id: &str,
        exec_id: &str,
        status: &str,
        start: &str,
        finish: Option<&str>,
        progress: Option<&str>,
    ) -> HistoryRunRecord {
        HistoryRunRecord::builder()
            .id(id)
            .execution_id(exec_id)
            .work_item_id("wrk_root")
            .execution_kind("chore_implementation")
            .status(status)
            .driver("codex")
            .created_at(start)
            .started_at(start)
            .maybe_finished_at(finish)
            .maybe_semantic_progress_at(progress)
            .build()
    }

    #[test]
    fn stale_reap_retry_states_outcome_last_activity_and_pr_attribution() {
        let mut first = exec("exec_1", "orphaned", "1790010500", "1790010500", Some("1790018240"));
        first.stale_reap_last_progress_at = Some("1790010980".into());
        first.stale_reap_threshold_secs = Some(7200);
        first.stale_reap_path = Some("tmux_auto_reap".into());
        let mut second = exec("exec_2", "completed", "1790019200", "1790019200", Some("1790035340"));
        second.pr_url = Some("https://github.com/spinyfin/mono/pull/999".into());
        second.run_done_outcome = Some("delivered".into());

        let snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_root")
            .root(root())
            .executions(vec![first, second])
            .runs(vec![
                run(
                    "run_1",
                    "exec_1",
                    "orphaned",
                    "1790010500",
                    Some("1790018240"),
                    Some("1790010980"),
                ),
                run("run_2", "exec_2", "completed", "1790019200", Some("1790035340"), None),
            ])
            .audit_rows(vec![
                boss_engine_storage_values::work_item_history::HistoryAuditRow::builder()
                    .id(1)
                    .work_item_id("wrk_root")
                    .property("pr_url")
                    .new_value("https://github.com/spinyfin/mono/pull/999")
                    .actor("engine")
                    .changed_at("1790035340")
                    .basis("bind_pr")
                    .build(),
            ])
            .attention_items(vec![
                boss_engine_storage_values::work_item_history::HistoryAttentionItemRecord::builder()
                    .id("att_hung")
                    .work_item_id("wrk_root")
                    .execution_id("exec_1")
                    .kind("worker_hung")
                    .status("open")
                    .title("Worker hung")
                    .created_at("1790018240")
                    .build(),
            ])
            .build();

        let history = crate::build_work_item_history(&snapshot, false, 1_790_040_000);
        let finished_1 = history.events.iter().find(|e| e.id == "run_finished:run_1").unwrap();
        assert_eq!(finished_1.outcome.as_deref(), Some("orphaned"));
        assert_eq!(
            finished_1.title,
            "codex implementation run finished (orphaned (idle >2h, reaped as stale), 2h 9m)"
        );
        assert_eq!(
            finished_1.metadata.get("outcome_cause"),
            Some(&json!("orphaned (idle >2h, reaped as stale)"))
        );
        assert_eq!(
            finished_1.metadata.get("last_activity_epoch_s"),
            Some(&json!(1_790_010_980))
        );
        assert_eq!(finished_1.metadata.get("attempt_number"), Some(&json!(1)));
        assert_eq!(finished_1.metadata.get("attempt_label"), Some(&json!("Attempt 1")));

        let finished_2 = history.events.iter().find(|e| e.id == "run_finished:run_2").unwrap();
        assert_eq!(finished_2.outcome.as_deref(), Some("completed"));
        assert_eq!(
            finished_2.title,
            "codex implementation run finished (completed, 4h 29m)"
        );
        assert_eq!(
            finished_2.metadata.get("attempt_label"),
            Some(&json!("Attempt 2 — retry after attempt 1 was reaped"))
        );
        assert_eq!(finished_2.metadata.get("predecessor_attempt"), Some(&json!(1)));
        assert_eq!(finished_2.metadata.get("predecessor_outcome"), Some(&json!("orphaned")));
        assert!(
            !finished_2.metadata.contains_key("last_activity_epoch_s"),
            "completed retry had no material last-activity lag"
        );

        let pr = history
            .events
            .iter()
            .find(|e| e.kind == WorkItemHistoryEventKind::PrOpened)
            .unwrap();
        assert_eq!(pr.metadata.get("execution_id"), Some(&json!("exec_2")));
        assert_eq!(pr.metadata.get("execution_attributed_via"), Some(&json!("pr_url")));
        assert_eq!(pr.metadata.get("attempt_number"), Some(&json!(2)));

        let hung = history
            .events
            .iter()
            .find(|e| e.kind == WorkItemHistoryEventKind::AttentionRaised)
            .unwrap();
        assert_eq!(hung.metadata.get("execution_id"), Some(&json!("exec_1")));
        assert_eq!(hung.metadata.get("attempt_number"), Some(&json!(1)));

        let off = crate::build_work_item_history_with(
            &snapshot,
            crate::WorkItemHistoryBuildOptions {
                estimate_usd: false,
                generated_at_epoch_s: 1_790_040_000,
                attempt_story: false,
                plain_timeline: true,
            },
        );
        let off_finish = off.events.iter().find(|e| e.id == "run_finished:run_1").unwrap();
        assert_eq!(off_finish.title, "codex implementation run finished (orphaned, 2h 9m)");
        assert!(!off_finish.metadata.contains_key("attempt_number"));
        assert!(!off_finish.metadata.contains_key("outcome_cause"));
    }

    #[test]
    fn ambiguous_pr_url_is_left_unattributed() {
        let mut first = exec("exec_a", "completed", "100", "100", Some("200"));
        first.pr_url = Some("https://github.com/spinyfin/mono/pull/1".into());
        let mut second = exec("exec_b", "completed", "300", "300", Some("400"));
        second.pr_url = Some("https://github.com/spinyfin/mono/pull/1".into());
        let mut event = WorkItemHistoryEvent::builder()
            .id("pr")
            .work_item_id("wrk_root")
            .kind(WorkItemHistoryEventKind::PrOpened)
            .title("Pull request opened")
            .links(vec![WorkItemHistoryLink {
                kind: WorkItemHistoryLinkKind::PullRequest,
                label: "PR".into(),
                target: "https://github.com/spinyfin/mono/pull/1".into(),
            }])
            .build();
        event.occurred_at_epoch_s = Some(500);
        let snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_root")
            .root(root())
            .executions(vec![first, second])
            .build();
        let attempts = number_attempts(&snapshot, &[]);
        assert!(attribute_pr_event(&event, &attempts).is_none());
    }

    #[test]
    fn idle_threshold_formats_as_greater_than_duration() {
        let mut exec = exec("e", "orphaned", "1", "1", Some("2"));
        exec.stale_reap_threshold_secs = Some(7200);
        assert_eq!(orphaned_cause(&exec, None), "orphaned (idle >2h, reaped as stale)");
        exec.stale_reap_threshold_secs = None;
        exec.stale_reap_path = Some("cadence_fallback".into());
        assert_eq!(orphaned_cause(&exec, None), "orphaned (reaped as stale)");
    }

    #[test]
    fn failed_and_non_stale_orphaned_attempts_include_recorded_error_reason() {
        let mut failed_exec = exec("exec_fail", "failed", "100", "100", Some("200"));
        failed_exec.last_error = Some("build failed on missing crate".into());
        let failed_run = run("run_fail", "exec_fail", "failed", "100", Some("200"), None);

        let mut orphaned_exec = exec("exec_orph", "orphaned", "300", "300", Some("400"));
        orphaned_exec.last_error = Some("pane disappeared\nwhile idle".into());
        let mut orphaned_run = run("run_orph", "exec_orph", "orphaned", "300", Some("400"), None);
        orphaned_run.result_summary = Some("worker exited".into());

        let snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_root")
            .root(root())
            .executions(vec![failed_exec, orphaned_exec])
            .runs(vec![failed_run, orphaned_run])
            .build();
        let history = crate::build_work_item_history(&snapshot, false, 500);

        let fail_ev = history.events.iter().find(|e| e.id == "run_finished:run_fail").unwrap();
        assert_eq!(
            fail_ev.title,
            "codex implementation run finished (failed (build failed on missing crate), 1m 40s)"
        );
        assert_eq!(fail_ev.detail.as_deref(), Some("build failed on missing crate"));

        let orph_ev = history.events.iter().find(|e| e.id == "run_finished:run_orph").unwrap();
        assert_eq!(
            orph_ev.title,
            "codex implementation run finished (orphaned (pane disappeared while idle), 1m 40s)"
        );
        assert_eq!(
            orph_ev.detail.as_deref(),
            Some("worker exited\npane disappeared\nwhile idle")
        );
    }

    #[test]
    fn resolved_attention_and_question_events_keep_execution_attribution() {
        let first = exec("exec_1", "completed", "100", "100", Some("200"));
        let snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_root")
            .root(root())
            .executions(vec![first])
            .attention_items(vec![
                boss_engine_storage_values::work_item_history::HistoryAttentionItemRecord::builder()
                    .id("att_1")
                    .work_item_id("wrk_root")
                    .execution_id("exec_1")
                    .kind("hung_worker")
                    .status("resolved")
                    .title("Worker hung; inspect or restart")
                    .created_at("150")
                    .resolved_at("180")
                    .build(),
                boss_engine_storage_values::work_item_history::HistoryAttentionItemRecord::builder()
                    .id("att_legacy")
                    .work_item_id("wrk_root")
                    .kind("hung_worker")
                    .status("open")
                    .title("Legacy hung")
                    .created_at("120")
                    .build(),
            ])
            .operator_questions(vec![
                boss_engine_storage_values::work_item_history::HistoryOperatorQuestionRecord::builder()
                    .id("q_1")
                    .work_item_id("wrk_root")
                    .execution_id("exec_1")
                    .status("answered")
                    .question_json(r#"{"question":"Proceed?"}"#)
                    .answer_json(r#"{"answer":"yes"}"#)
                    .created_at("140")
                    .answered_at("160")
                    .build(),
            ])
            .build();
        let history = crate::build_work_item_history(&snapshot, false, 500);
        let att_resolved = history
            .events
            .iter()
            .find(|e| e.id == "attention_item_resolved:att_1")
            .unwrap();
        assert_eq!(att_resolved.metadata.get("execution_id"), Some(&json!("exec_1")));
        assert_eq!(att_resolved.metadata.get("attempt_number"), Some(&json!(1)));

        let att_legacy = history
            .events
            .iter()
            .find(|e| e.id == "attention_item_raised:att_legacy")
            .unwrap();
        assert!(!att_legacy.metadata.contains_key("execution_id"));
        assert!(!att_legacy.metadata.contains_key("attempt_number"));

        let q_resolved = history.events.iter().find(|e| e.id == "question_resolved:q_1").unwrap();
        assert_eq!(q_resolved.metadata.get("execution_id"), Some(&json!("exec_1")));
        assert_eq!(q_resolved.metadata.get("attempt_number"), Some(&json!(1)));
    }

    #[test]
    fn earlier_runs_of_an_execution_keep_their_own_status_and_error() {
        let mut retried = exec("exec_1", "completed", "100", "100", Some("500"));
        retried.last_error = Some("driver refused: quota".into());
        retried.run_done_outcome = Some("delivered".into());
        let mut deferred = run("run_1", "exec_1", "cancelled", "100", Some("200"), Some("110"));
        deferred.error_text = Some("waiting for driver quota".into());
        let silent = run("run_2", "exec_1", "cancelled", "210", Some("220"), None);
        let done = run("run_3", "exec_1", "completed", "300", Some("500"), None);
        let snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_root")
            .root(root())
            .executions(vec![retried])
            .runs(vec![deferred, silent, done])
            .build();

        let history = crate::build_work_item_history(&snapshot, false, 600);
        let finish = |id: &str| history.events.iter().find(|e| e.id == id).unwrap();

        let first = finish("run_finished:run_1");
        assert_eq!(first.outcome.as_deref(), Some("cancelled"));
        assert_eq!(first.title, "codex implementation run finished (cancelled, 1m 40s)");
        assert_eq!(first.detail.as_deref(), Some("waiting for driver quota"));
        assert!(!first.metadata.contains_key("outcome_cause"));
        assert!(!first.metadata.contains_key("last_activity_epoch_s"));
        assert!(!first.metadata.contains_key("run_done_outcome"));

        assert_eq!(finish("run_finished:run_2").detail, None);

        let last = finish("run_finished:run_3");
        assert_eq!(last.outcome.as_deref(), Some("completed"));
        assert_eq!(last.title, "codex implementation run finished (completed, 3m 20s)");
        assert_eq!(
            last.detail, None,
            "the refusal reason is stale after a successful retry"
        );
    }

    #[test]
    fn parallel_pr_reviews_are_not_numbered_or_titled_as_retries() {
        let mut review_1 = exec("exec_rev_1", "failed", "100", "100", Some("200"));
        review_1.kind = "pr_review".into();
        review_1.last_error = Some("reviewer timed out".into());
        let mut review_2 = exec("exec_rev_2", "completed", "101", "101", Some("250"));
        review_2.kind = "pr_review".into();
        let mut run_1 = run("run_rev_1", "exec_rev_1", "failed", "100", Some("200"), None);
        run_1.execution_kind = "pr_review".into();
        let mut run_2 = run("run_rev_2", "exec_rev_2", "completed", "101", Some("250"), None);
        run_2.execution_kind = "pr_review".into();

        let snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_root")
            .root(root())
            .executions(vec![review_1, review_2])
            .runs(vec![run_1, run_2])
            .build();
        let history = crate::build_work_item_history(&snapshot, false, 300);

        let finish_1 = history
            .events
            .iter()
            .find(|e| e.id == "run_finished:run_rev_1")
            .unwrap();
        let finish_2 = history
            .events
            .iter()
            .find(|e| e.id == "run_finished:run_rev_2")
            .unwrap();
        for event in [finish_1, finish_2] {
            assert!(!event.metadata.contains_key("attempt_number"));
            assert!(!event.metadata.contains_key("attempt_label"));
            assert!(!event.metadata.contains_key("predecessor_attempt"));
            assert!(!event.metadata.contains_key("predecessor_outcome"));
        }
        assert_eq!(
            finish_1.title,
            "codex review run finished (failed (reviewer timed out), 1m 40s)"
        );
        assert_eq!(finish_2.title, "codex review run finished (completed, 2m 29s)");
    }

    #[test]
    fn retried_non_implementation_executions_are_numbered_with_their_own_noun() {
        for (kind, noun) in [
            ("investigation_implementation", "Investigation implementation"),
            ("project_design", "Project design"),
            ("product_design", "Product design"),
            ("ci_remediation", "CI repair"),
            ("conflict_resolution", "Conflict resolution"),
        ] {
            let mut first = exec("exec_1", "failed", "100", "100", Some("200"));
            first.kind = kind.into();
            let mut second = exec("exec_2", "completed", "210", "210", Some("300"));
            second.kind = kind.into();
            let snapshot = WorkItemHistorySnapshot::builder()
                .requested_work_item_id("wrk_root")
                .root(root())
                .executions(vec![first, second])
                .runs(vec![
                    run("run_1", "exec_1", "failed", "100", Some("200"), None),
                    run("run_2", "exec_2", "completed", "210", Some("300"), None),
                ])
                .build();
            let history = crate::build_work_item_history(&snapshot, false, 400);

            let retry = history.events.iter().find(|e| e.id == "run_finished:run_2").unwrap();
            assert_eq!(
                retry.metadata.get("attempt_label"),
                Some(&json!(format!("{noun} 2 — retry after attempt 1 failed")))
            );
            assert_eq!(retry.metadata.get("predecessor_attempt"), Some(&json!(1)));
        }
    }

    #[test]
    fn unlaunched_implementation_execution_is_skipped_from_numbering_and_retries() {
        let queued_cancelled = HistoryExecutionRecord::builder()
            .id("exec_queued")
            .work_item_id("wrk_root")
            .kind("chore_implementation")
            .status("cancelled")
            .driver("codex")
            .created_at("100")
            .finished_at("105")
            .build();
        let first_run_exec = exec("exec_launched_1", "failed", "110", "110", Some("200"));
        let second_run_exec = exec("exec_launched_2", "completed", "210", "210", Some("300"));

        let snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_root")
            .root(root())
            .executions(vec![queued_cancelled, first_run_exec, second_run_exec])
            .runs(vec![
                run("run_1", "exec_launched_1", "failed", "110", Some("200"), None),
                run("run_2", "exec_launched_2", "completed", "210", Some("300"), None),
            ])
            .build();
        let history = crate::build_work_item_history(&snapshot, false, 400);

        let finish_1 = history.events.iter().find(|e| e.id == "run_finished:run_1").unwrap();
        assert_eq!(finish_1.metadata.get("attempt_number"), Some(&json!(1)));
        assert_eq!(finish_1.metadata.get("attempt_label"), Some(&json!("Attempt 1")));
        assert!(!finish_1.metadata.contains_key("predecessor_attempt"));

        let finish_2 = history.events.iter().find(|e| e.id == "run_finished:run_2").unwrap();
        assert_eq!(finish_2.metadata.get("attempt_number"), Some(&json!(2)));
        assert_eq!(
            finish_2.metadata.get("attempt_label"),
            Some(&json!("Attempt 2 — retry after attempt 1 failed"))
        );
    }

    #[test]
    fn non_root_revision_attempt_labels_include_revision_identity() {
        let rev = HistoryTaskRecord::builder()
            .id("wrk_rev")
            .short_id(42)
            .name("Fix review findings")
            .kind("chore")
            .status("in_review")
            .parent_task_id("wrk_root")
            .created_at("1790001000")
            .updated_at("1790001000")
            .created_via("pr_review:1")
            .build();
        let mut rev_exec_1 = exec("exec_rev_1", "failed", "200", "200", Some("250"));
        rev_exec_1.work_item_id = "wrk_rev".into();
        rev_exec_1.kind = "revision_implementation".into();
        let mut rev_exec_2 = exec("exec_rev_2", "completed", "260", "260", Some("300"));
        rev_exec_2.work_item_id = "wrk_rev".into();
        rev_exec_2.kind = "revision_implementation".into();
        let mut rev_run_1 = run("run_rev_1", "exec_rev_1", "failed", "200", Some("250"), None);
        rev_run_1.work_item_id = "wrk_rev".into();
        rev_run_1.execution_kind = "revision_implementation".into();
        let mut rev_run_2 = run("run_rev_2", "exec_rev_2", "completed", "260", Some("300"), None);
        rev_run_2.work_item_id = "wrk_rev".into();
        rev_run_2.execution_kind = "revision_implementation".into();

        let snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_root")
            .root(root())
            .revisions(vec![rev])
            .executions(vec![rev_exec_1, rev_exec_2])
            .runs(vec![rev_run_1, rev_run_2])
            .build();
        let history = crate::build_work_item_history(&snapshot, false, 400);

        let finish_1 = history
            .events
            .iter()
            .find(|e| e.id == "run_finished:run_rev_1")
            .unwrap();
        let finish_2 = history
            .events
            .iter()
            .find(|e| e.id == "run_finished:run_rev_2")
            .unwrap();
        assert_eq!(
            finish_1.metadata.get("attempt_label"),
            Some(&json!("Revision #42 · Attempt 1"))
        );
        assert_eq!(
            finish_2.metadata.get("attempt_label"),
            Some(&json!("Revision #42 · Attempt 2 — retry after attempt 1 failed"))
        );
    }

    #[test]
    fn owner_question_attempt_renders_waiting_without_failed_wrapper() {
        let mut first = exec("exec_1", "failed", "1790010500", "1790010500", Some("1790014100"));
        first.terminal_cause = Some(boss_protocol::TERMINAL_CAUSE_AWAITING_OWNER_ANSWER.into());
        first.last_error = Some("Waiting for an answer: Merge despite the red check?".into());
        let second = exec("exec_2", "completed", "1790015000", "1790015000", Some("1790018600"));
        let snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_root")
            .root(root())
            .executions(vec![first, second])
            .runs(vec![
                run("run_1", "exec_1", "failed", "1790010500", Some("1790014100"), None),
                run("run_2", "exec_2", "completed", "1790015000", Some("1790018600"), None),
            ])
            .build();

        let history = crate::build_work_item_history(&snapshot, false, 1_790_040_000);
        let finished_1 = history.events.iter().find(|e| e.id == "run_finished:run_1").unwrap();
        assert_eq!(
            finished_1.metadata.get("outcome_cause"),
            Some(&json!("awaiting owner answer"))
        );
        assert!(
            finished_1.title.contains("(awaiting owner answer"),
            "unexpected title: {}",
            finished_1.title
        );
        assert!(
            !finished_1.title.contains("failed"),
            "owner-question title must not say failed: {}",
            finished_1.title
        );

        let finished_2 = history.events.iter().find(|e| e.id == "run_finished:run_2").unwrap();
        assert_eq!(
            finished_2.metadata.get("attempt_label"),
            Some(&json!("Attempt 2 — retry after attempt 1 was waiting for an answer"))
        );
    }
}
