//! Engine-owned blocked and waiting reason summaries for kanban cards,
//! popovers, and Navigator surfaces.
//!
//! Clients render `StatusReasonSummary` and `WaitBlockerRef` as given rather
//! than reconstructing prose from raw `blocked_reason` codes or folded
//! revision subsets. Genuinely unknown block reasons explicitly state
//! `"reason unknown"` and emit a rate-limited diagnostic log with enough
//! state to close the gap.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use boss_engine_storage_values::attention_kinds::WORKSPACE_POSITIONING_REFUSED;
use boss_engine_storage_values::dispatch_wait::{
    DISPATCH_WAIT_REASON_AWAITING_DISPATCH, DISPATCH_WAIT_REASON_DISPATCH_PAUSED, DISPATCH_WAIT_REASON_DRIVER_QUOTA,
    DISPATCH_WAIT_REASON_FAILURE_BACKOFF, DISPATCH_WAIT_REASON_FOCUS_MODE, DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT,
    DISPATCH_WAIT_REASON_UNCLASSIFIED, DISPATCH_WAIT_REASON_WAITING_DEPENDENCY,
};
use boss_github::pr_url::repo_pr_label;
use boss_metrics::population_timing::{PopulationTrace, elapsed_ms, segment};
use boss_protocol::{
    BLOCKED_REASON_AWAITING_GATEKEEPER, BLOCKED_REASON_CI_FLAKY_RETRIGGERED, BLOCKED_REASON_EXECUTION_RECOVERY_FAILED,
    DispatchWaitBlocker, ExecutionStatus, StatusReasonSummary, Task, TaskKind, TaskRuntime, TaskStatus, WaitBlockerRef,
};

use super::*;

/// How long one unknown-block-reason anomaly stays suppressed in logs so
/// repeated board reads do not spam while persistent gaps still resurface.
const UNKNOWN_BLOCK_LOG_TTL_SECS: i64 = 3600;

static UNKNOWN_BLOCK_REPORTED: LazyLock<Mutex<HashMap<String, (i64, i64)>>> = LazyLock::new(Mutex::default);

/// Metadata loaded in bulk for blocking tasks or projects.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct BlockerRow {
    id: String,
    product_id: String,
    short_id: Option<i64>,
    kind: String,
    title: String,
    status: String,
    pr_url: Option<String>,
    merge_queue_state: Option<String>,
    merge_queue_detail: Option<String>,
    ci_required_state: Option<String>,
    pr_mergeable_state: Option<String>,
    review_required_state: Option<String>,
    blocked_reason: Option<String>,
}

impl BlockerRow {
    fn state_label(&self) -> String {
        match self.status.as_str() {
            "in_review" => pr_state_label(
                self.merge_queue_state.as_deref(),
                self.merge_queue_detail.as_deref(),
                self.pr_mergeable_state.as_deref(),
                self.ci_required_state.as_deref(),
                self.review_required_state.as_deref(),
            ),
            "blocked" => match self.blocked_reason.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(reason) => format!("blocked: {}", short_blocked_label(reason)),
                None => "blocked: reason unknown".to_owned(),
            },
            "active" => "in progress".to_owned(),
            "todo" => "queued".to_owned(),
            "done" => "done".to_owned(),
            "archived" => "archived".to_owned(),
            other => other.replace('_', " "),
        }
    }

    fn to_ref(&self) -> WaitBlockerRef {
        let pr_url = self
            .pr_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let pr_label = pr_url.as_deref().and_then(repo_pr_label);
        WaitBlockerRef::builder()
            .work_item_id(&self.id)
            .product_id(&self.product_id)
            .maybe_short_id(self.short_id)
            .kind(&self.kind)
            .title(&self.title)
            .status(&self.status)
            .maybe_pr_url(pr_url)
            .maybe_pr_label(pr_label)
            .state_label(self.state_label())
            .build()
    }

    fn to_dispatch_blocker(&self) -> DispatchWaitBlocker {
        let pr_url = self
            .pr_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let pr_label = pr_url.as_deref().and_then(repo_pr_label);
        DispatchWaitBlocker::builder()
            .work_item_id(&self.id)
            .product_id(&self.product_id)
            .maybe_short_id(self.short_id)
            .kind(&self.kind)
            .title(&self.title)
            .maybe_pr_url(pr_url)
            .maybe_pr_label(pr_label)
            .state_label(self.state_label())
            .build()
    }
}

/// Inputs for classifying an `in_review` PR's state into `(tone, label)`.
///
/// `BlockerRow` populates the base SQL columns; `blocked_prerequisites`
/// additionally supplies projected `Task` fields (in-progress revision,
/// merge-blocking, AI review state, and merge-readiness).
#[derive(Default, bon::Builder)]
pub(crate) struct PrStateInputs<'a> {
    pub(crate) merge_queue_state: Option<&'a str>,
    pub(crate) merge_queue_detail: Option<&'a str>,
    pub(crate) pr_mergeable_state: Option<&'a str>,
    pub(crate) ci_required_state: Option<&'a str>,
    pub(crate) review_required_state: Option<&'a str>,
    #[builder(default)]
    pub(crate) has_in_progress_revision: bool,
    #[builder(default)]
    pub(crate) in_revision_blocked_only: bool,
    #[builder(default)]
    pub(crate) merge_blocking_blocks_review: bool,
    #[builder(default)]
    pub(crate) ai_reviewing: bool,
    pub(crate) ai_review_state: Option<&'a str>,
    #[builder(default)]
    pub(crate) ready_for_review: bool,
}

/// Classify an `in_review` PR's state using the shared precedence ladder.
/// Returns `(tone, label)` where `label` is `None` when no more specific
/// state applies (callers like `pr_state_label` default that to `"in review"`).
pub(crate) fn classify_pr_state(inputs: &PrStateInputs<'_>) -> (&'static str, Option<String>) {
    if inputs.merge_queue_state == Some("queued") {
        if let Some(pos) = inputs
            .merge_queue_detail
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .and_then(|val| val.get("position").and_then(|p| p.as_i64()))
        {
            return ("pending", Some(format!("in merge queue, position {pos}")));
        }
        return ("pending", Some("in merge queue".to_owned()));
    }
    if inputs.merge_queue_state == Some("auto_merge_enabled") {
        return ("pending", Some("merge requested".to_owned()));
    }
    if inputs.has_in_progress_revision {
        if inputs.in_revision_blocked_only {
            return ("attention", Some("revision blocked".to_owned()));
        }
        return ("pending", Some("revision in progress".to_owned()));
    }
    if inputs.pr_mergeable_state == Some("conflicting") {
        return ("attention", Some("merge conflict".to_owned()));
    }
    if inputs.merge_blocking_blocks_review {
        return ("attention", Some("needs your attention".to_owned()));
    }
    if inputs.review_required_state == Some("changes_requested") {
        return ("attention", Some("changes requested".to_owned()));
    }
    if inputs.ci_required_state == Some("fail") {
        return ("attention", Some("CI failed".to_owned()));
    }
    if inputs.ai_reviewing
        || matches!(
            inputs.ai_review_state,
            Some(AI_REVIEW_STATE_REVIEWING | AI_REVIEW_STATE_REVIEW_QUEUED)
        )
    {
        return ("pending", Some("AI review in progress".to_owned()));
    }
    if inputs.ai_review_state == Some(AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS) {
        return ("pending", Some("AI review findings".to_owned()));
    }
    if inputs.ai_review_state == Some(AI_REVIEW_STATE_NOT_REVIEWED) {
        return ("pending", Some("awaiting AI review".to_owned()));
    }
    if inputs.ci_required_state == Some("in_progress") {
        return ("pending", Some("CI running".to_owned()));
    }
    if inputs.ready_for_review {
        return ("attention", Some("needs your merge".to_owned()));
    }
    ("pending", None)
}

fn pr_state_label(
    merge_queue_state: Option<&str>,
    merge_queue_detail: Option<&str>,
    pr_mergeable_state: Option<&str>,
    ci_required_state: Option<&str>,
    review_required_state: Option<&str>,
) -> String {
    classify_pr_state(
        &PrStateInputs::builder()
            .maybe_merge_queue_state(merge_queue_state)
            .maybe_merge_queue_detail(merge_queue_detail)
            .maybe_pr_mergeable_state(pr_mergeable_state)
            .maybe_ci_required_state(ci_required_state)
            .maybe_review_required_state(review_required_state)
            .build(),
    )
    .1
    .unwrap_or_else(|| "in review".to_owned())
}

/// Build an enriched [`DispatchWaitBlocker`] for a single work item or project
/// id, used by `queued_wait::blocker_for`.
pub(crate) fn dispatch_blocker_for(conn: &Connection, id: &str) -> Result<Option<DispatchWaitBlocker>> {
    let rows = load_blocker_rows(conn, &[id])?;
    Ok(rows.get(id).map(BlockerRow::to_dispatch_blocker))
}

fn load_blocker_rows(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, BlockerRow>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut rows_by_id = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT id, product_id, short_id, name, status, pr_url,
                merge_queue_state, merge_queue_detail, ci_required_state,
                pr_mergeable_state, review_required_state, blocked_reason
         FROM tasks
         WHERE id IN (SELECT value FROM json_each(?1))",
    )?;
    let task_rows = stmt.query_map([id_array(ids)], |row| {
        Ok(BlockerRow {
            id: row.get(0)?,
            product_id: row.get(1)?,
            short_id: row.get(2)?,
            kind: "task".to_owned(),
            title: row.get(3)?,
            status: row.get(4)?,
            pr_url: row.get(5)?,
            merge_queue_state: row.get(6)?,
            merge_queue_detail: row.get(7)?,
            ci_required_state: row.get(8)?,
            pr_mergeable_state: row.get(9)?,
            review_required_state: row.get(10)?,
            blocked_reason: row.get(11)?,
        })
    })?;
    for row in task_rows {
        let row = row?;
        rows_by_id.insert(row.id.clone(), row);
    }

    let missing_ids: Vec<&str> = ids.iter().copied().filter(|id| !rows_by_id.contains_key(*id)).collect();
    if !missing_ids.is_empty() {
        let mut proj_stmt = conn.prepare(
            "SELECT id, product_id, short_id, name, status
             FROM projects
             WHERE id IN (SELECT value FROM json_each(?1))",
        )?;
        let proj_rows = proj_stmt.query_map([id_array(&missing_ids)], |row| {
            Ok(BlockerRow {
                id: row.get(0)?,
                product_id: row.get(1)?,
                short_id: row.get(2)?,
                kind: "project".to_owned(),
                title: row.get(3)?,
                status: row.get(4)?,
                pr_url: None,
                merge_queue_state: None,
                merge_queue_detail: None,
                ci_required_state: None,
                pr_mergeable_state: None,
                review_required_state: None,
                blocked_reason: None,
            })
        })?;
        for row in proj_rows {
            let row = row?;
            rows_by_id.insert(row.id.clone(), row);
        }
    }
    Ok(rows_by_id)
}

/// Short phrase for a known `blocked_reason` code, or `None` if unrecognized.
fn known_blocked_reason(reason: &str) -> Option<(&'static str, &'static str)> {
    // Returns (tone, phrase).
    match reason {
        "dependency" => Some(("pending", "waiting on dependency")),
        "human" => Some(("attention", "needs human action")),
        "review_feedback" => Some(("attention", "reviewer requested changes")),
        "merge_conflict" => Some(("attention", "merge conflict needs attention")),
        "ci_failure" => Some(("pending", "CI failure repair in progress")),
        "ci_failure_exhausted" => Some(("attention", "CI auto-fix exhausted")),
        BLOCKED_REASON_CI_FLAKY_RETRIGGERED => Some(("pending", "CI re-run after flaky failure")),
        "deletion_signoff" => Some(("attention", "awaiting deletion sign-off")),
        "awaiting_operator_answer" => Some(("attention", "awaiting your answer")),
        BLOCKED_REASON_AWAITING_GATEKEEPER => Some(("attention", "awaiting gatekeeper decision")),
        "worker_failed" => Some(("attention", "worker failed")),
        WORKSPACE_POSITIONING_REFUSED => Some(("attention", "workspace positioning refused")),
        BLOCKED_REASON_EXECUTION_RECOVERY_FAILED => Some(("attention", "execution recovery failed")),
        BLOCKED_REASON_PR_BINDING_UNRESOLVED => Some(("attention", "pull request binding unresolved")),
        "spawning_attempt_retired_unsuccessfully" => Some(("attention", "fix attempt ended unsuccessfully")),
        "parent_pr_closed" => Some(("attention", "parent pull request closed")),
        "question_dismissed" => Some(("attention", "question dismissed; waiting for explicit start")),
        "dispatch_failed" => Some(("attention", "dispatch failed")),
        _ => None,
    }
}

/// Classify a non-empty, trimmed `blocked_reason` string into
/// `(tone, human_phrase, reason_unknown)`.
///
/// Shared between `status_reason` and `blocked_prerequisites` so both
/// surfaces agree on tone/actionability, wording, and unknown-reason handling.
pub(crate) fn classify_blocked_reason_code(reason: &str) -> (&'static str, String, bool) {
    if reason.eq_ignore_ascii_case("unknown") {
        ("pending", "reason unknown".to_owned(), true)
    } else if let Some((tone, phrase)) = known_blocked_reason(reason) {
        (tone, phrase.to_owned(), false)
    } else if is_machine_code(reason) {
        ("pending", format!("reason unknown ({reason})"), true)
    } else {
        ("attention", reason.to_owned(), false)
    }
}

fn short_blocked_label(reason: &str) -> String {
    classify_blocked_reason_code(reason).1
}

fn is_machine_code(raw: &str) -> bool {
    !raw.is_empty()
        && raw
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn capitalize_wait(text: String) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => text,
    }
}

/// Shared waiting-dependency sentence used by blocked summaries and
/// `waiting_dependency` runtime labels.
fn waiting_dependency_phrase(pr_label: Option<&str>, title: &str, state: &str) -> String {
    if let Some(pr) = pr_label.filter(|s| !s.is_empty()) {
        let merge = if state == "in review" { " to merge" } else { "" };
        format!("waiting for {title} — {pr}{merge} ({state}, dependency)")
    } else {
        format!("waiting for \"{title}\" ({state}, dependency)")
    }
}

/// Runtime caption for a `waiting_dependency` wait behind `blocker`.
pub(crate) fn waiting_dependency_wait_label(blocker: &DispatchWaitBlocker) -> Option<String> {
    let title = blocker.title.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let pr_label = blocker.pr_label.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if title.is_none() && pr_label.is_none() {
        return None;
    }
    let state = blocker
        .state_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("waiting");
    Some(waiting_dependency_phrase(
        pr_label,
        title.unwrap_or("dependency"),
        state,
    ))
}

fn format_blocker_line(blocker: &WaitBlockerRef) -> String {
    let state = blocker.state_label.as_deref().unwrap_or(&blocker.status);
    match blocker.pr_label.as_deref() {
        Some(pr) => format!("{} — {pr} ({state})", blocker.title),
        None => match blocker.short_id {
            Some(n) => {
                let prefix = if blocker.kind == "project" { 'P' } else { 'T' };
                format!("{prefix}{n}: {} ({state})", blocker.title)
            }
            None => format!("{} ({state})", blocker.title),
        },
    }
}

fn format_dependency_summary(
    blockers: Vec<WaitBlockerRef>,
    blocked_detail: Option<&str>,
    missing_ids: &[String],
) -> StatusReasonSummary {
    let detail_note = blocked_detail.map(str::trim).filter(|s| !s.is_empty());
    if blockers.is_empty() {
        if !missing_ids.is_empty() {
            let mut detail_lines = vec![format!("Missing prerequisite record: {}", missing_ids.join(", "))];
            if let Some(note) = detail_note {
                detail_lines.push(note.to_owned());
            }
            return StatusReasonSummary::builder()
                .tone("pending")
                .summary(format!("Waiting for missing dependency ({})", missing_ids[0]))
                .detail(detail_lines.join("\n"))
                .build();
        }
        if let Some(note) = detail_note {
            return StatusReasonSummary::builder()
                .tone("pending")
                .summary(format!("{note} (dependency)"))
                .build();
        }
        return StatusReasonSummary::builder()
            .tone("pending")
            .summary("Waiting for dependency (no gating prerequisite recorded)")
            .detail("Marked blocked on dependency, but no unsatisfied prerequisite edge is currently present.")
            .build();
    }

    let summary = if blockers.len() == 1 {
        let b = &blockers[0];
        let state = b.state_label.as_deref().unwrap_or(&b.status);
        capitalize_wait(waiting_dependency_phrase(b.pr_label.as_deref(), &b.title, state))
    } else {
        let first = &blockers[0];
        let first_name = first
            .pr_label
            .as_deref()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("\"{}\"", first.title));
        let rest = blockers.len() - 1;
        let noun = if rest == 1 { "dependency" } else { "dependencies" };
        format!("Waiting for {first_name} and {rest} other {noun} (dependency)")
    };

    let mut detail_lines: Vec<String> = blockers.iter().map(format_blocker_line).collect();
    if let Some(note) = detail_note
        && !detail_lines.iter().any(|line| line == note)
        && note != summary
    {
        detail_lines.push(note.to_owned());
    }
    let detail = if detail_lines.is_empty() {
        None
    } else {
        Some(detail_lines.join("\n"))
    };

    StatusReasonSummary::builder()
        .tone("pending")
        .summary(summary)
        .maybe_detail(detail)
        .blockers(blockers)
        .build()
}

fn should_log_unknown_block(key: &str, now: i64) -> bool {
    let Ok(mut map) = UNKNOWN_BLOCK_REPORTED.lock() else {
        return true;
    };
    map.retain(|_, (_, last_seen)| now.saturating_sub(*last_seen) < UNKNOWN_BLOCK_LOG_TTL_SECS);
    match map.get_mut(key) {
        Some((last_reported, last_seen)) => {
            *last_seen = now;
            if now.saturating_sub(*last_reported) >= UNKNOWN_BLOCK_LOG_TTL_SECS {
                *last_reported = now;
                true
            } else {
                false
            }
        }
        None => {
            map.insert(key.to_owned(), (now, now));
            true
        }
    }
}

fn log_unknown_block_reason(task: &Task, runtime: Option<&TaskRuntime>, context: &str) {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let key = format!(
        "{}:{}:{}",
        context,
        task.id,
        task.blocked_reason.as_deref().unwrap_or("(none)")
    );
    if !should_log_unknown_block(&key, now) {
        return;
    }
    tracing::warn!(
        context,
        work_item_id = %task.id,
        parent_task_id = task.parent_task_id.as_deref().unwrap_or("(none)"),
        kind = task.kind.as_str(),
        status = task.status.as_str(),
        blocked_reason = task.blocked_reason.as_deref().unwrap_or("(none)"),
        blocked_detail = task.blocked_detail.as_deref().unwrap_or("(none)"),
        last_status_actor = %task.last_status_actor,
        execution_status = runtime.and_then(|r| r.execution_status.as_ref()).map(ExecutionStatus::as_str).unwrap_or("(none)"),
        dispatch_wait_reason = runtime.and_then(|r| r.dispatch_wait_reason.as_deref()).unwrap_or("(none)"),
        "blocked work item has missing or unrecognized blocked_reason"
    );
}

fn classify_blocked_task(
    task: &Task,
    runtime: Option<&TaskRuntime>,
    gating_ids: Option<&[String]>,
    blocker_rows: &HashMap<String, BlockerRow>,
    for_revision_surface: bool,
) -> StatusReasonSummary {
    let raw_reason = task.blocked_reason.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let detail = task
        .blocked_detail
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    match raw_reason {
        Some("dependency") => {
            let mut blockers = Vec::new();
            let mut missing_ids = Vec::new();
            for id in gating_ids.unwrap_or(&[]) {
                if let Some(row) = blocker_rows.get(id.as_str()) {
                    blockers.push(row.to_ref());
                } else {
                    missing_ids.push(id.clone());
                }
            }
            if blockers.is_empty() && missing_ids.is_empty() && detail.is_none() {
                log_unknown_block_reason(task, runtime, "dependency_without_prereqs");
            }
            format_dependency_summary(blockers, detail.as_deref(), &missing_ids)
        }
        Some(reason) if reason.eq_ignore_ascii_case("unknown") => {
            log_unknown_block_reason(task, runtime, "blocked_unknown_code");
            StatusReasonSummary::builder()
                .tone("pending")
                .summary(if for_revision_surface {
                    "blocked — reason unknown"
                } else {
                    "Blocked: reason unknown"
                })
                .maybe_detail(detail)
                .reason_unknown(true)
                .build()
        }
        Some(reason) => {
            if let Some((tone, phrase)) = known_blocked_reason(reason) {
                let summary = if for_revision_surface {
                    if tone == "attention" {
                        format!("needs attention — {phrase}")
                    } else {
                        phrase.to_owned()
                    }
                } else {
                    format!("Blocked: {phrase}")
                };
                StatusReasonSummary::builder()
                    .tone(tone)
                    .summary(summary)
                    .maybe_detail(detail)
                    .build()
            } else if is_machine_code(reason) {
                log_unknown_block_reason(task, runtime, "unrecognized_blocked_reason");
                let summary = if for_revision_surface {
                    format!("blocked — reason unknown ({reason})")
                } else {
                    format!("Blocked: reason unknown ({reason})")
                };
                StatusReasonSummary::builder()
                    .tone("pending")
                    .summary(summary)
                    .maybe_detail(detail)
                    .reason_unknown(true)
                    .build()
            } else {
                // Human-authored custom tag/label (e.g. "🚧 Future").
                let summary = if for_revision_surface {
                    format!("blocked — {reason}")
                } else {
                    format!("Blocked: {reason}")
                };
                StatusReasonSummary::builder()
                    .tone("attention")
                    .summary(summary)
                    .maybe_detail(detail)
                    .build()
            }
        }
        None => {
            log_unknown_block_reason(task, runtime, "missing_blocked_reason");
            StatusReasonSummary::builder()
                .tone("pending")
                .summary(if for_revision_surface {
                    "blocked — reason unknown"
                } else {
                    "Blocked: reason unknown"
                })
                .maybe_detail(detail)
                .reason_unknown(true)
                .build()
        }
    }
}

fn summarize_open_revisions(
    revisions: &[&Task],
    runtimes: &HashMap<&str, &TaskRuntime>,
    gating_by_item: &HashMap<String, Vec<String>>,
    blocker_rows: &HashMap<String, BlockerRow>,
) -> StatusReasonSummary {
    let blocked: Vec<&Task> = revisions
        .iter()
        .copied()
        .filter(|r| r.status == TaskStatus::Blocked)
        .collect();
    let unblocked: Vec<&Task> = revisions
        .iter()
        .copied()
        .filter(|r| r.status != TaskStatus::Blocked)
        .collect();

    if unblocked.is_empty() {
        // Every open revision is blocked.
        let mut classified: Vec<(&Task, StatusReasonSummary)> = blocked
            .iter()
            .map(|rev| {
                let summary = classify_blocked_task(
                    rev,
                    runtimes.get(rev.id.as_str()).copied(),
                    gating_by_item.get(&rev.id).map(Vec::as_slice),
                    blocker_rows,
                    true,
                );
                (*rev, summary)
            })
            .collect();
        // Priority: attention > pending (known) > reason_unknown.
        classified.sort_by_key(|(_, s)| match (s.tone.as_str(), s.reason_unknown) {
            ("attention", _) => 0u8,
            (_, false) => 1u8,
            _ => 2u8,
        });
        let (_, mut primary) = classified.remove(0);
        if !classified.is_empty() {
            let mut extra_lines: Vec<String> = primary.detail.into_iter().collect();
            let mut seen_blockers: HashSet<String> = primary.blockers.iter().map(|b| b.work_item_id.clone()).collect();
            for (rev, other) in classified {
                let seq = rev.revision_seq.map(|n| format!("R{n}: ")).unwrap_or_default();
                extra_lines.push(format!("{seq}{}", other.summary));
                if let Some(d) = other.detail {
                    extra_lines.push(d);
                }
                for b in other.blockers {
                    if seen_blockers.insert(b.work_item_id.clone()) {
                        primary.blockers.push(b);
                    }
                }
                primary.reason_unknown |= other.reason_unknown;
            }
            primary.detail = Some(extra_lines.join("\n"));
        }
        return primary;
    }

    // At least one open revision is not blocked (`todo` or `active`).
    let any_running = unblocked.iter().any(|rev| {
        runtimes
            .get(rev.id.as_str())
            .and_then(|rt| rt.execution_status.as_ref())
            .is_some_and(|st| matches!(st, ExecutionStatus::Running | ExecutionStatus::WaitingHuman))
    });
    if any_running {
        return StatusReasonSummary::builder()
            .tone("progress")
            .summary("running")
            .build();
    }

    // Check if an unblocked revision has a specific dispatch wait reason.
    for rev in &unblocked {
        if let Some(rt) = runtimes.get(rev.id.as_str())
            && let Some(reason) = rt.dispatch_wait_reason.as_deref().filter(|r| !r.trim().is_empty())
        {
            if reason == DISPATCH_WAIT_REASON_AWAITING_DISPATCH {
                return StatusReasonSummary::builder()
                    .tone("progress")
                    .summary("queued for dispatch")
                    .build();
            }
            if reason == DISPATCH_WAIT_REASON_WAITING_DEPENDENCY
                && let Some(gating) = gating_by_item.get(&rev.id)
                && !gating.is_empty()
            {
                let blockers: Vec<WaitBlockerRef> = gating
                    .iter()
                    .filter_map(|id| blocker_rows.get(id.as_str()).map(BlockerRow::to_ref))
                    .collect();
                let missing: Vec<String> = gating
                    .iter()
                    .filter(|id| !blocker_rows.contains_key(id.as_str()))
                    .cloned()
                    .collect();
                return format_dependency_summary(blockers, None, &missing);
            }
            if reason == DISPATCH_WAIT_REASON_UNCLASSIFIED {
                return StatusReasonSummary::builder()
                    .tone("pending")
                    .summary("waiting — reason unknown")
                    .maybe_detail(rt.dispatch_wait_label.clone())
                    .reason_unknown(true)
                    .build();
            }
            let label = rt
                .dispatch_wait_label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(reason);
            let tone = if matches!(
                reason,
                DISPATCH_WAIT_REASON_FAILURE_BACKOFF
                    | DISPATCH_WAIT_REASON_DRIVER_QUOTA
                    | DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT
                    | DISPATCH_WAIT_REASON_FOCUS_MODE
                    | DISPATCH_WAIT_REASON_DISPATCH_PAUSED
            ) {
                "pending"
            } else {
                "progress"
            };
            let mut blockers = Vec::new();
            let mut detail = None;
            if let Some(blocker) = rt.dispatch_wait_blocker.as_ref()
                && let Some(row) = blocker_rows.get(blocker.work_item_id.as_str())
            {
                let b_ref = row.to_ref();
                detail = Some(format_blocker_line(&b_ref));
                blockers.push(b_ref);
            }
            return StatusReasonSummary::builder()
                .tone(tone)
                .summary(label)
                .maybe_detail(detail)
                .blockers(blockers)
                .build();
        }
    }

    StatusReasonSummary::builder()
        .tone("progress")
        .summary("queued or running")
        .build()
}

/// Walk a revision chain upward through `parent_lookup` to its non-revision
/// chain root (bounded at 20 hops to guard against cycles).
pub(crate) fn walk_to_root(start: &str, parent_lookup: &HashMap<String, (TaskKind, Option<String>)>) -> Option<String> {
    let mut cur = start.to_owned();
    for _ in 0..20 {
        let (kind, parent_id) = parent_lookup.get(&cur)?;
        if *kind != TaskKind::Revision {
            return Some(cur);
        }
        cur = parent_id.clone()?;
    }
    None
}

/// Attach `blocked_status_summary` on every `status == blocked` card and
/// `in_progress_revision_status` on every chain-root card with open revisions.
///
/// Returns the resolved `gating_by_item` map so downstream passes (such as
/// `blocked_prerequisites::attach`) can reuse it without repeating
/// `gating_prereqs_for` queries.
///
/// Runs zero SQL statements when no card is blocked on a dependency or waiting
/// on a blocker. Otherwise each dependency-blocked (or waiting-dependency)
/// item still resolves gating via `deps::gating_prereqs_for` (several point
/// queries per item), then blocker metadata is loaded in one batched query.
/// Statement counts are recorded on `db.status_reason` when `trace`
/// is provided.
pub(crate) fn attach(
    conn: &Connection,
    tasks: &mut [Task],
    chores: &mut [Task],
    runtimes: &HashMap<&str, &TaskRuntime>,
    mut trace: Option<&mut PopulationTrace>,
) -> Result<HashMap<String, Vec<String>>> {
    // 1. Build chain-root lookup for open revisions.
    let mut parent_lookup: HashMap<String, (TaskKind, Option<String>)> = HashMap::new();
    for t in tasks.iter().chain(chores.iter()) {
        parent_lookup.insert(t.id.clone(), (t.kind.clone(), t.parent_task_id.clone()));
    }

    // Group open revision indices by chain root.
    let mut open_revs_by_root: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, t) in tasks.iter().enumerate() {
        if t.kind == TaskKind::Revision
            && t.status.can_still_change_pr()
            && let Some(root_id) = walk_to_root(&t.id, &parent_lookup)
        {
            open_revs_by_root.entry(root_id).or_default().push(idx);
        }
    }

    // 2. Collect every item that needs gating prerequisite lookup, plus any
    //    blocker ids already named on open revisions' runtimes.
    let mut dep_item_ids: Vec<String> = Vec::new();
    let mut blocker_ids: Vec<String> = Vec::new();
    for t in tasks.iter().chain(chores.iter()) {
        if t.status == TaskStatus::Blocked && t.blocked_reason.as_deref() == Some("dependency") {
            dep_item_ids.push(t.id.clone());
        } else if t.kind == TaskKind::Revision
            && t.status.can_still_change_pr()
            && let Some(rt) = runtimes.get(t.id.as_str())
        {
            if rt.dispatch_wait_reason.as_deref() == Some(DISPATCH_WAIT_REASON_WAITING_DEPENDENCY) {
                dep_item_ids.push(t.id.clone());
            }
            if let Some(blocker) = rt.dispatch_wait_blocker.as_ref() {
                blocker_ids.push(blocker.work_item_id.clone());
            }
        }
    }
    dep_item_ids.sort();
    dep_item_ids.dedup();

    let started = Instant::now();
    let needs_lookups = !dep_item_ids.is_empty() || !blocker_ids.is_empty();
    let (gating_by_item, blocker_rows, query_count) = if needs_lookups {
        let counter = super::db_diagnostics::StatementCounter::install(conn);
        let mut gating_by_item: HashMap<String, Vec<String>> = HashMap::new();
        for id in &dep_item_ids {
            let prereqs = deps::gating_prereqs_for(conn, id)?;
            blocker_ids.extend(prereqs.iter().cloned());
            gating_by_item.insert(id.clone(), prereqs);
        }
        blocker_ids.sort();
        blocker_ids.dedup();
        let blocker_id_refs: Vec<&str> = blocker_ids.iter().map(String::as_str).collect();
        let blocker_rows = load_blocker_rows(conn, &blocker_id_refs)?;
        (gating_by_item, blocker_rows, counter.total())
    } else {
        (HashMap::new(), HashMap::new(), 0)
    };
    if needs_lookups && let Some(trace) = trace.as_mut() {
        trace.record_nplus1(
            segment::DB_STATUS_REASON,
            elapsed_ms(started),
            dep_item_ids.len(),
            query_count,
        );
    }

    // 3. Compute `in_progress_revision_status` for chain roots before mutating
    //    `tasks` / `chores`.
    let mut root_rev_summaries: HashMap<String, StatusReasonSummary> = HashMap::new();
    for (root_id, rev_indices) in &open_revs_by_root {
        let revs: Vec<&Task> = rev_indices.iter().map(|&idx| &tasks[idx]).collect();
        let summary = summarize_open_revisions(&revs, runtimes, &gating_by_item, &blocker_rows);
        root_rev_summaries.insert(root_id.clone(), summary);
    }

    // 4. Populate `blocked_status_summary` and `in_progress_revision_status`.
    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        if task.status == TaskStatus::Blocked {
            task.blocked_status_summary = Some(Box::new(classify_blocked_task(
                task,
                runtimes.get(task.id.as_str()).copied(),
                gating_by_item.get(&task.id).map(Vec::as_slice),
                &blocker_rows,
                false,
            )));
        } else {
            task.blocked_status_summary = None;
        }
        task.in_progress_revision_status = root_rev_summaries.remove(&task.id).map(Box::new);
    }
    Ok(gating_by_item)
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{AddDependencyInput, CreateChoreInput, CreateProductInput, CreateRevisionInput};

    struct OpenPrChecker;
    impl PrStateChecker for OpenPrChecker {
        fn check(&self, _pr_url: &str) -> Result<PrOpenState> {
            Ok(PrOpenState::Open)
        }
    }

    fn make_product(db: &WorkDb, name: &str) -> Product {
        db.create_product(CreateProductInput {
            name: name.to_owned(),
            repo_remote_url: Some("https://github.com/brianduff/isse.git".to_owned()),
            ..Default::default()
        })
        .unwrap()
    }

    fn make_chore(db: &WorkDb, product_id: &str, name: &str) -> Task {
        db.create_chore(
            CreateChoreInput::builder()
                .product_id(product_id)
                .name(name)
                .autostart(false)
                .build(),
        )
        .unwrap()
    }

    fn make_revision(db: &WorkDb, parent_id: &str, name: &str) -> Task {
        db.create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(parent_id)
                .name(name)
                .description(name)
                .autostart(false)
                .build(),
            &OpenPrChecker,
        )
        .unwrap()
    }

    /// Codes `stuck_report` classifies by name (its `blocked_reason` match arms,
    /// plus engine-written codes that would otherwise fall through as unknown).
    const ENGINE_KNOWN_BLOCKED_REASONS: &[&str] = &[
        "dependency",
        "human",
        "review_feedback",
        "merge_conflict",
        "ci_failure",
        "ci_failure_exhausted",
        BLOCKED_REASON_CI_FLAKY_RETRIGGERED,
        "deletion_signoff",
        "awaiting_operator_answer",
        BLOCKED_REASON_AWAITING_GATEKEEPER,
        "worker_failed",
        WORKSPACE_POSITIONING_REFUSED,
        BLOCKED_REASON_EXECUTION_RECOVERY_FAILED,
        BLOCKED_REASON_PR_BINDING_UNRESOLVED,
        "spawning_attempt_retired_unsuccessfully",
        "parent_pr_closed",
        "question_dismissed",
        "dispatch_failed",
    ];

    #[test]
    fn every_engine_known_blocked_reason_maps_to_a_known_summary() {
        for code in ENGINE_KNOWN_BLOCKED_REASONS {
            let (tone, phrase) =
                known_blocked_reason(code).unwrap_or_else(|| panic!("{code} must have a known phrase"));
            assert!(!phrase.contains("unknown"), "{code}: {phrase}");
            assert_ne!(tone, "");
            let db = WorkDb::open_in_memory().unwrap();
            let product = make_product(&db, "Known reasons");
            let item = make_chore(&db, &product.id, code);
            {
                let conn = db.connect().unwrap();
                conn.execute(
                    "UPDATE tasks SET status = 'blocked', blocked_reason = ?2 WHERE id = ?1",
                    params![&item.id, *code],
                )
                .unwrap();
            }
            let tree = db.get_work_tree(&product.id).unwrap();
            let card = tree.chores.iter().find(|c| c.id == item.id).unwrap();
            let summary = card
                .blocked_status_summary
                .as_ref()
                .unwrap_or_else(|| panic!("{code} must project a blocked summary"));
            assert!(
                !summary.reason_unknown,
                "{code} was reported as unknown: {}",
                summary.summary
            );
            assert!(
                !summary.summary.to_ascii_lowercase().contains("reason unknown"),
                "{code}: {}",
                summary.summary
            );
            assert!(
                summary
                    .summary
                    .to_ascii_lowercase()
                    .contains(&phrase.to_ascii_lowercase())
                    || (*code == "dependency" && summary.summary.to_ascii_lowercase().contains("dependency")),
                "{code}: summary={} phrase={phrase}",
                summary.summary
            );
        }
    }

    #[test]
    fn dependency_blocked_revision_names_pr_title_and_state() {
        let db = WorkDb::open_in_memory().unwrap();
        let product = make_product(&db, "Isse");
        let dep = make_chore(&db, &product.id, "Add parser support");
        let parent = make_chore(&db, &product.id, "Rebase target");
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/brianduff/isse/pull/259' WHERE id = ?1",
                [&dep.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/brianduff/isse/pull/260' WHERE id = ?1",
                [&parent.id],
            )
            .unwrap();
        }
        let rev = make_revision(&db, &parent.id, "Rebase onto main");
        db.add_dependency(AddDependencyInput {
            dependent: rev.id.clone(),
            prerequisite: dep.id.clone(),
            relation: Some("blocks".to_owned()),
        })
        .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency' WHERE id = ?1",
                [&rev.id],
            )
            .unwrap();
        }

        let tree = db.get_work_tree(&product.id).unwrap();
        let parent_card = tree.chores.iter().find(|c| c.id == parent.id).unwrap();
        assert!(parent_card.has_in_progress_revision);
        assert!(parent_card.in_revision_blocked_only);
        let rev_status = parent_card
            .in_progress_revision_status
            .as_ref()
            .expect("parent must carry engine-authored revision status");
        assert_eq!(rev_status.tone, "pending");
        assert_eq!(
            rev_status.summary,
            "Waiting for Add parser support — isse#259 to merge (in review, dependency)"
        );
        assert!(!rev_status.reason_unknown);
        assert!(
            rev_status
                .detail
                .as_deref()
                .unwrap_or_default()
                .contains("Add parser support — isse#259 (in review)"),
            "detail={:?}",
            rev_status.detail
        );
        assert_eq!(rev_status.blockers.len(), 1);
        assert_eq!(
            rev_status.blockers[0].pr_url.as_deref(),
            Some("https://github.com/brianduff/isse/pull/259")
        );
        assert_eq!(rev_status.blockers[0].pr_label.as_deref(), Some("isse#259"));
        assert_eq!(rev_status.blockers[0].state_label.as_deref(), Some("in review"));

        // The revision itself also carries the same concrete blocked summary.
        let rev_card = tree.tasks.iter().find(|t| t.id == rev.id).unwrap();
        let blocked = rev_card.blocked_status_summary.as_ref().unwrap();
        assert_eq!(
            blocked.summary,
            "Waiting for Add parser support — isse#259 to merge (in review, dependency)"
        );
        assert_eq!(blocked.blockers.len(), 1);

        // Single-item get_work_item must agree with the board tree.
        let single_parent = match db.get_work_item(&parent.id).unwrap() {
            WorkItem::Chore(c) | WorkItem::Task(c) => c,
            other => panic!("expected chore/task, got {other:?}"),
        };
        assert_eq!(
            single_parent
                .in_progress_revision_status
                .as_ref()
                .map(|s| s.summary.as_str()),
            Some("Waiting for Add parser support — isse#259 to merge (in review, dependency)")
        );
    }

    #[test]
    fn blocked_revision_with_missing_reason_explicitly_reports_reason_unknown() {
        let db = WorkDb::open_in_memory().unwrap();
        let product = make_product(&db, "Isse");
        let parent = make_chore(&db, &product.id, "Parent PR");
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/brianduff/isse/pull/261' WHERE id = ?1",
                [&parent.id],
            )
            .unwrap();
        }
        let rev = make_revision(&db, &parent.id, "Follow-up fix");
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = NULL, blocked_detail = NULL WHERE id = ?1",
                [&rev.id],
            )
            .unwrap();
        }

        let tree = db.get_work_tree(&product.id).unwrap();
        let parent_card = tree.chores.iter().find(|c| c.id == parent.id).unwrap();
        let rev_status = parent_card.in_progress_revision_status.as_ref().unwrap();
        assert_eq!(rev_status.tone, "pending");
        assert_eq!(rev_status.summary, "blocked — reason unknown");
        assert!(rev_status.reason_unknown);

        let rev_card = tree.tasks.iter().find(|t| t.id == rev.id).unwrap();
        let blocked = rev_card.blocked_status_summary.as_ref().unwrap();
        assert_eq!(blocked.summary, "Blocked: reason unknown");
        assert!(blocked.reason_unknown);
    }

    #[test]
    fn open_revision_waiting_on_chain_serialization_surfaces_sequencing_reason() {
        let db = WorkDb::open_in_memory().unwrap();
        let product = make_product(&db, "Mono");
        let parent = make_chore(&db, &product.id, "Parent PR");
        let writer = make_chore(&db, &product.id, "Live PR writer");
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/900' WHERE id = ?1",
                [&parent.id],
            )
            .unwrap();
        }
        let rev = make_revision(&db, &parent.id, "Queued follow-up");
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
                 VALUES ('exec_writer', ?1, 'chore_implementation', 'running', 'https://github.com/spinyfin/mono.git', '2026-12-04T00:00:00Z')",
                [&writer.id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, dispatch_wait_reason, dispatch_wait_blocker_id, created_at)
                 VALUES ('exec_rev', ?1, 'revision_implementation', 'ready', 'https://github.com/spinyfin/mono.git', 'chain_serialized', ?2, '2026-12-04T00:00:01Z')",
                params![&rev.id, &writer.id],
            )
            .unwrap();
        }

        let tree = db.get_work_tree(&product.id).unwrap();
        let parent_card = tree.chores.iter().find(|c| c.id == parent.id).unwrap();
        let rev_status = parent_card.in_progress_revision_status.as_ref().unwrap();
        assert_eq!(rev_status.tone, "progress");
        assert_eq!(
            rev_status.summary,
            "another run on the same pull request is in progress"
        );
        assert_eq!(rev_status.blockers.len(), 1);
        assert_eq!(rev_status.blockers[0].title, "Live PR writer");
    }

    #[test]
    fn review_reservation_wait_surfaces_capacity_suffix_only_when_deferred() {
        use boss_protocol::{DispatchFocus, DispatchFocusTargetKind};
        let db = WorkDb::open_in_memory().unwrap();
        let product = make_product(&db, "Mono");
        let full = make_chore(&db, &product.id, "Awaiting review pool");
        let eligible = make_chore(&db, &product.id, "Awaiting next admission pass");
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/901', pr_head_sha = 'head901', updated_at = '1' WHERE id = ?1",
                [&full.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/902', pr_head_sha = 'head902', updated_at = '1' WHERE id = ?1",
                [&eligible.id],
            )
            .unwrap();
        }
        let revision = make_revision(&db, &full.id, "Review-producing revision");
        db.file_admission_deferred_attention(&revision.id, "https://github.com/spinyfin/mono/pull/901")
            .unwrap();
        let mut focus = DispatchFocus::default();
        focus.insert(DispatchFocusTargetKind::Product, "another-product".to_owned());
        db.save_dispatch_focus(&focus).unwrap();
        db.file_admission_deferred_attention(&eligible.id, "https://github.com/spinyfin/mono/pull/902")
            .unwrap();
        db.save_dispatch_focus(&DispatchFocus::default()).unwrap();
        {
            let conn = db.connect().unwrap();
            // A revision-filed capacity marker must classify both the root and revision.
            let (_, held) = super::super::unscheduled_wait::review_attention_holds_among(
                &conn,
                &[&full.id, &revision.id, &eligible.id],
                &chain_roots(&conn, &[&full.id, &revision.id, &eligible.id]).unwrap(),
            )
            .unwrap();
            assert_eq!(held, HashSet::from([full.id.clone(), revision.id.clone()]));
            conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&revision.id])
                .unwrap();
        }

        let tree = db.get_work_tree(&product.id).unwrap();
        let full_rt = tree.task_runtimes.iter().find(|r| r.work_item_id == full.id).unwrap();
        assert_eq!(full_rt.dispatch_wait_reason.as_deref(), Some("review_reservation"));
        assert_eq!(
            full_rt.dispatch_wait_label.as_deref(),
            Some("waiting for a review reservation (review pool full)")
        );
        let full_card = tree.chores.iter().find(|c| c.id == full.id).unwrap();
        let full_nav = full_card.navigator.as_ref().and_then(|n| n.root.as_ref()).unwrap();
        assert_eq!(
            full_nav.reason_label,
            "Waiting for a review reservation (review pool full)"
        );

        let eligible_rt = tree
            .task_runtimes
            .iter()
            .find(|r| r.work_item_id == eligible.id)
            .unwrap();
        assert_eq!(eligible_rt.dispatch_wait_reason.as_deref(), Some("review_reservation"));
        assert_eq!(
            eligible_rt.dispatch_wait_label.as_deref(),
            Some("waiting for a review reservation")
        );
        assert!(
            !eligible_rt
                .dispatch_wait_label
                .as_deref()
                .unwrap_or_default()
                .contains("review pool full")
        );
        let eligible_card = tree.chores.iter().find(|c| c.id == eligible.id).unwrap();
        let eligible_nav = eligible_card.navigator.as_ref().and_then(|n| n.root.as_ref()).unwrap();
        assert_eq!(eligible_nav.reason_label, "Waiting for a review reservation");
    }

    #[test]
    fn waiting_dependency_runtime_names_in_review_pr_title_and_state() {
        let db = WorkDb::open_in_memory().unwrap();
        let product = make_product(&db, "Isse");
        let prereq = make_chore(&db, &product.id, "Add parser support");
        let dependent = make_chore(&db, &product.id, "Needs parser");
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'in_review', ci_required_state = 'in_progress', pr_url = 'https://github.com/brianduff/isse/pull/259' WHERE id = ?1",
                [&prereq.id],
            )
            .unwrap();
        }
        db.add_dependency(AddDependencyInput {
            dependent: dependent.id.clone(),
            prerequisite: prereq.id.clone(),
            relation: None,
        })
        .unwrap();
        // `add_dependency` engine-blocks the dependent. Restore a startable
        // card so this covers the waiting_dependency runtime path (not the
        // blocked-card summary).
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'todo', blocked_reason = NULL, autostart = 1 WHERE id = ?1",
                [&dependent.id],
            )
            .unwrap();
        }
        db.reconcile_product_executions(&product.id).unwrap();

        let tree = db.get_work_tree(&product.id).unwrap();
        let rt = tree
            .task_runtimes
            .iter()
            .find(|r| r.work_item_id == dependent.id)
            .unwrap();
        assert_eq!(rt.dispatch_wait_reason.as_deref(), Some("waiting_dependency"));
        assert_eq!(
            rt.dispatch_wait_label.as_deref(),
            Some("waiting for Add parser support — isse#259 (CI running, dependency)")
        );
        let blocker = rt.dispatch_wait_blocker.as_ref().expect("blocker");
        assert_eq!(blocker.title.as_deref(), Some("Add parser support"));
        assert_eq!(blocker.pr_label.as_deref(), Some("isse#259"));
        assert_eq!(blocker.state_label.as_deref(), Some("CI running"));
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency' WHERE id = ?1",
                [&dependent.id],
            )
            .unwrap();
        }
        let blocked_tree = db.get_work_tree(&product.id).unwrap();
        let blocked_card = blocked_tree.chores.iter().find(|c| c.id == dependent.id).unwrap();
        assert_eq!(
            blocked_card.blocked_status_summary.as_ref().unwrap().summary,
            "Waiting for Add parser support — isse#259 (CI running, dependency)"
        );
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET merge_queue_state = 'queued', merge_queue_detail = '{\"position\": 3}' WHERE id = ?1",
                [&prereq.id],
            )
            .unwrap();
        }
        let queued_tree = db.get_work_tree(&product.id).unwrap();
        let queued_card = queued_tree.chores.iter().find(|c| c.id == dependent.id).unwrap();
        assert_eq!(
            queued_card.blocked_status_summary.as_ref().unwrap().summary,
            "Waiting for Add parser support — isse#259 (in merge queue, position 3, dependency)"
        );
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'todo', blocked_reason = NULL WHERE id = ?1",
                [&dependent.id],
            )
            .unwrap();
        }
        db.reconcile_product_executions(&product.id).unwrap();
        let waiting_tree = db.get_work_tree(&product.id).unwrap();
        let waiting = waiting_tree
            .task_runtimes
            .iter()
            .find(|r| r.work_item_id == dependent.id)
            .unwrap();
        assert_eq!(
            waiting.dispatch_wait_label.as_deref(),
            Some("waiting for Add parser support — isse#259 (in merge queue, position 3, dependency)")
        );
        let card = tree.chores.iter().find(|c| c.id == dependent.id).unwrap();
        assert_ne!(card.status, TaskStatus::Blocked);
    }

    #[test]
    fn blocked_prereq_state_label_uses_known_reason_phrase() {
        let db = WorkDb::open_in_memory().unwrap();
        let product = make_product(&db, "Gate");
        let prereq = make_chore(&db, &product.id, "Needs a decision");
        let dependent = make_chore(&db, &product.id, "Blocked on gatekeeper");
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = ?2 WHERE id = ?1",
                params![&prereq.id, BLOCKED_REASON_AWAITING_GATEKEEPER],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency' WHERE id = ?1",
                [&dependent.id],
            )
            .unwrap();
        }
        db.add_dependency(AddDependencyInput {
            dependent: dependent.id.clone(),
            prerequisite: prereq.id.clone(),
            relation: Some("blocks".to_owned()),
        })
        .unwrap();

        let tree = db.get_work_tree(&product.id).unwrap();
        let card = tree.chores.iter().find(|c| c.id == dependent.id).unwrap();
        let blocked = card.blocked_status_summary.as_ref().unwrap();
        assert_eq!(blocked.blockers.len(), 1);
        assert_eq!(
            blocked.blockers[0].state_label.as_deref(),
            Some("blocked: awaiting gatekeeper decision")
        );
        assert!(!blocked.blockers[0].state_label.as_deref().unwrap().contains("unknown"));
    }
}
