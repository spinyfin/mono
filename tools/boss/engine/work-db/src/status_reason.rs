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
    DISPATCH_WAIT_REASON_AWAITING_DISPATCH, DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY,
    DISPATCH_WAIT_REASON_DISPATCH_PAUSED, DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION, DISPATCH_WAIT_REASON_DRIVER_QUOTA,
    DISPATCH_WAIT_REASON_FAILURE_BACKOFF, DISPATCH_WAIT_REASON_FOCUS_MODE, DISPATCH_WAIT_REASON_HUMAN_REVIEW,
    DISPATCH_WAIT_REASON_KIRO_CONCURRENCY, DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT, DISPATCH_WAIT_REASON_UNCLASSIFIED,
    DISPATCH_WAIT_REASON_WAITING_DEPENDENCY, actor_for_wait_reason, dispatch_wait_phrase,
};
use boss_github::pr_url::repo_pr_label;
use boss_metrics::population_timing::{PopulationTrace, elapsed_ms, segment};
use boss_protocol::{
    BLOCKED_REASON_AWAITING_GATEKEEPER, BLOCKED_REASON_CI_FLAKY_RETRIGGERED, BLOCKED_REASON_EXECUTION_RECOVERY_FAILED,
    BLOCKED_REASON_WAITING_MAIN_CI, DispatchWaitBlocker, ExecutionStatus, MERGE_BLOCKING_KIND_RESOLVING_CONFLICT,
    StatusReasonSummary, Task, TaskKind, TaskRuntime, TaskStatus, WaitBlockerRef,
};

use super::wait_root::{WaitRoot, resolve_among};

use super::*;
use boss_protocol::{NEXT_ACTOR_BOSS, NEXT_ACTOR_EXTERNAL, NEXT_ACTOR_HUMAN};

/// How long one unknown-block-reason anomaly stays suppressed in logs so
/// repeated board reads do not spam while persistent gaps still resurface.
const UNKNOWN_BLOCK_LOG_TTL_SECS: i64 = 3600;

static UNKNOWN_BLOCK_REPORTED: LazyLock<Mutex<HashMap<String, (i64, i64)>>> = LazyLock::new(Mutex::default);

/// `slug/T<n> Name` (`P` for a project): how a card names an item from another
/// product.
pub(super) fn qualified_name(product_slug: &str, kind: &str, short_id: Option<i64>, title: &str) -> String {
    match short_id {
        Some(n) => {
            let prefix = if kind == "project" { 'P' } else { 'T' };
            format!("{product_slug}/{prefix}{n} {title}")
        }
        None => format!("{product_slug} {title}"),
    }
}

/// Metadata loaded in bulk for blocking tasks or projects.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct BlockerRow {
    id: String,
    product_id: String,
    product_slug: String,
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
            "in_review" => {
                review_state(
                    self.merge_queue_state.as_deref(),
                    self.merge_queue_detail.as_deref(),
                    self.pr_mergeable_state.as_deref(),
                    self.ci_required_state.as_deref(),
                    self.review_required_state.as_deref(),
                )
                .0
            }
            "blocked" => blocked_state(self.blocked_reason.as_deref()).0,
            "active" => "in progress".to_owned(),
            "todo" => "queued".to_owned(),
            "done" => "done".to_owned(),
            "archived" => "archived".to_owned(),
            other => other.replace('_', " "),
        }
    }

    /// The title as a reader in `reader_product_id` should see it. A row from
    /// another product is not on that reader's board, so it is named in full.
    fn title_for(&self, reader_product_id: &str) -> String {
        if self.product_id == reader_product_id {
            self.title.clone()
        } else {
            qualified_name(&self.product_slug, &self.kind, self.short_id, &self.title)
        }
    }

    fn next_actor(&self) -> &'static str {
        match self.status.as_str() {
            "in_review" => {
                review_state(
                    self.merge_queue_state.as_deref(),
                    self.merge_queue_detail.as_deref(),
                    self.pr_mergeable_state.as_deref(),
                    self.ci_required_state.as_deref(),
                    self.review_required_state.as_deref(),
                )
                .1
            }
            "blocked" => blocked_state(self.blocked_reason.as_deref()).1,
            "active" | "todo" if self.kind != "project" => NEXT_ACTOR_BOSS,
            _ => NEXT_ACTOR_HUMAN,
        }
    }

    fn to_ref(&self, reader_product_id: &str) -> WaitBlockerRef {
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
            .title(self.title_for(reader_product_id))
            .status(&self.status)
            .maybe_pr_url(pr_url)
            .maybe_pr_label(pr_label)
            .state_label(self.state_label())
            .next_actor(self.next_actor())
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
            .next_actor(self.next_actor())
            .build()
    }
}

pub(super) fn review_state(
    merge_queue_state: Option<&str>,
    merge_queue_detail: Option<&str>,
    pr_mergeable_state: Option<&str>,
    ci_required_state: Option<&str>,
    review_required_state: Option<&str>,
) -> (String, &'static str) {
    if merge_queue_state == Some("queued") {
        if let Some(pos) = merge_queue_detail
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .and_then(|val| val.get("position").and_then(|p| p.as_i64()))
        {
            return (format!("in merge queue, position {pos}"), NEXT_ACTOR_EXTERNAL);
        }
        return ("in merge queue".to_owned(), NEXT_ACTOR_EXTERNAL);
    }
    if merge_queue_state == Some("auto_merge_enabled") {
        return ("merge requested".to_owned(), NEXT_ACTOR_EXTERNAL);
    }
    if pr_mergeable_state == Some("conflicting") {
        return ("merge conflict".to_owned(), NEXT_ACTOR_HUMAN);
    }
    if ci_required_state == Some("fail") {
        return ("CI failed".to_owned(), NEXT_ACTOR_HUMAN);
    }
    if matches!(ci_required_state, Some("in_progress" | "pending")) {
        return ("CI running".to_owned(), NEXT_ACTOR_EXTERNAL);
    }
    if review_required_state == Some("changes_requested") {
        return ("changes requested".to_owned(), NEXT_ACTOR_HUMAN);
    }
    if matches!(review_required_state, Some("required" | "review_required")) {
        return (
            dispatch_wait_phrase(DISPATCH_WAIT_REASON_HUMAN_REVIEW),
            NEXT_ACTOR_HUMAN,
        );
    }
    let mergeable = pr_mergeable_state == Some("mergeable");
    let ci_ok = ci_required_state == Some("success");
    if mergeable && ci_ok {
        return ("ready to merge".to_owned(), NEXT_ACTOR_HUMAN);
    }
    ("in review".to_owned(), NEXT_ACTOR_HUMAN)
}

pub(super) fn blocked_state(reason: Option<&str>) -> (String, &'static str) {
    let reason = reason.map(str::trim).filter(|s| !s.is_empty());
    let label = reason
        .map(short_blocked_label)
        .unwrap_or_else(|| "blocked: reason unknown".to_owned());
    let actor = match reason {
        Some(BLOCKED_REASON_CI_FLAKY_RETRIGGERED | BLOCKED_REASON_WAITING_MAIN_CI) => NEXT_ACTOR_EXTERNAL,
        Some("ci_failure" | "dependency") => NEXT_ACTOR_BOSS,
        _ => NEXT_ACTOR_HUMAN,
    };
    (label, actor)
}

/// Build an enriched [`DispatchWaitBlocker`] for a single work item or project
/// id, used by `queued_wait::blocker_for`.
pub(crate) fn dispatch_blocker_for(conn: &Connection, id: &str) -> Result<Option<DispatchWaitBlocker>> {
    let rows = load_blocker_rows(conn, &[id])?;
    Ok(rows.get(id).map(BlockerRow::to_dispatch_blocker))
}

pub(crate) fn dispatch_blockers_many(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, DispatchWaitBlocker>> {
    Ok(load_blocker_rows(conn, ids)?
        .into_iter()
        .map(|(id, row)| (id, row.to_dispatch_blocker()))
        .collect())
}

fn load_blocker_rows(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, BlockerRow>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut rows_by_id = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT id, product_id, short_id, name, status, pr_url,
                merge_queue_state, merge_queue_detail, ci_required_state,
                pr_mergeable_state, review_required_state, blocked_reason,
                (SELECT slug FROM products WHERE products.id = tasks.product_id)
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
            product_slug: row.get(12)?,
        })
    })?;
    for row in task_rows {
        let row = row?;
        rows_by_id.insert(row.id.clone(), row);
    }

    let missing_ids: Vec<&str> = ids.iter().copied().filter(|id| !rows_by_id.contains_key(*id)).collect();
    if !missing_ids.is_empty() {
        let mut proj_stmt = conn.prepare(
            "SELECT id, product_id, short_id, name, status,
                    (SELECT slug FROM products WHERE products.id = projects.product_id)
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
                product_slug: row.get(5)?,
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
        BLOCKED_REASON_WAITING_MAIN_CI => Some(("pending", "waiting for main CI")),
        "deletion_signoff" => Some(("attention", "awaiting deletion sign-off")),
        "awaiting_operator_answer" => Some(("attention", "awaiting your answer")),
        crate::declared_incomplete::EDITING_BRIEF => Some(("attention", "awaiting your brief edit")),
        BLOCKED_REASON_AWAITING_GATEKEEPER => Some(("attention", "awaiting gatekeeper decision")),
        "worker_failed" => Some(("attention", "worker failed")),
        WORKSPACE_POSITIONING_REFUSED => Some(("attention", "workspace positioning refused")),
        BLOCKED_REASON_EXECUTION_RECOVERY_FAILED => Some(("attention", "execution recovery failed")),
        BLOCKED_REASON_PR_BINDING_UNRESOLVED => Some(("attention", "pull request binding unresolved")),
        "spawning_attempt_retired_unsuccessfully" => Some(("attention", "fix attempt ended unsuccessfully")),
        "parent_pr_closed" => Some(("attention", "parent pull request closed")),
        "question_dismissed" => Some(("attention", "question dismissed; waiting for explicit start")),
        "dispatch_failed" => Some(("attention", "dispatch failed")),
        crate::bg_cross_product_target::BLOCKED_REASON_REPO_MISMATCH => {
            Some(("attention", "declared repository does not match the product"))
        }
        _ => None,
    }
}

fn short_blocked_label(reason: &str) -> String {
    if let Some((_, phrase)) = known_blocked_reason(reason) {
        phrase.to_owned()
    } else if is_machine_code(reason) {
        format!("reason unknown ({reason})")
    } else {
        reason.to_owned()
    }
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

/// One detail line. A blocker from another product already carries its slug and
/// short id in the title, so it gets no second short-id prefix.
fn format_blocker_line(blocker: &WaitBlockerRef, reader_product_id: &str) -> String {
    let state = blocker.state_label.as_deref().unwrap_or(&blocker.status);
    match blocker.pr_label.as_deref() {
        Some(pr) => format!("{} — {pr} ({state})", blocker.title),
        None => match blocker.short_id.filter(|_| blocker.product_id == reader_product_id) {
            Some(n) => {
                let prefix = if blocker.kind == "project" { 'P' } else { 'T' };
                format!("{prefix}{n}: {} ({state})", blocker.title)
            }
            None => format!("{} ({state})", blocker.title),
        },
    }
}

fn format_dependency_summary(
    reader_product_id: &str,
    blockers: Vec<WaitBlockerRef>,
    blocked_detail: Option<&str>,
    missing_ids: &[String],
    walked: Option<&WaitRoot>,
) -> StatusReasonSummary {
    let detail_note = blocked_detail.map(str::trim).filter(|s| !s.is_empty());
    if let Some(root) = walked.filter(|root| !root.is_empty()) {
        let caption = root.caption();
        if !caption.is_empty() {
            let blockers = if root.roots.is_empty() {
                blockers
            } else {
                root.root_refs()
            };
            let mut detail_lines: Vec<String> = Vec::new();
            if let Some(chain) = root.chain_caption() {
                detail_lines.push(chain);
            }
            detail_lines.extend(
                blockers
                    .iter()
                    .map(|blocker| format_blocker_line(blocker, reader_product_id)),
            );
            if let Some(note) = detail_note
                && !detail_lines.iter().any(|line| line == note)
                && note != caption
            {
                detail_lines.push(note.to_owned());
            }
            let detail = if detail_lines.is_empty() {
                None
            } else {
                Some(detail_lines.join("\n"))
            };
            return StatusReasonSummary::builder()
                .tone(if root.cycle.is_some() { "attention" } else { "pending" })
                .summary(caption)
                .maybe_detail(detail)
                .blockers(blockers)
                .wait_chain(root.chain_refs())
                .maybe_next_actor(root.next_actor())
                .build();
        }
    }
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

    let mut detail_lines: Vec<String> = blockers
        .iter()
        .map(|blocker| format_blocker_line(blocker, reader_product_id))
        .collect();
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

/// Durable conflict-attempt state used by the card subtitle and the Review
/// section reason. `known_blocked_reason` stays a code-only fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MergeConflictAttemptCopy {
    /// A pending or running attempt, or a live conflict-fix revision.
    Resolving,
    /// Latest actionable attempt failed or was abandoned, and no fix is live.
    Failed,
    /// Blocked on a merge conflict with no failed attempt and no live fix.
    Neutral,
}

pub(crate) fn merge_conflict_attempt_copy(task: &Task) -> MergeConflictAttemptCopy {
    match task.merge_blocking_state.as_deref() {
        Some(state) if state.kind == MERGE_BLOCKING_KIND_RESOLVING_CONFLICT => MergeConflictAttemptCopy::Resolving,
        Some(state) if state.conflict_fix_failed => MergeConflictAttemptCopy::Failed,
        _ => MergeConflictAttemptCopy::Neutral,
    }
}

/// Rewrite a `merge_conflict` blocked summary from attempt state after
/// `merge_blocking` has been projected. Until then the fallback phrase is
/// the neutral `known_blocked_reason` mapping.
pub(crate) fn refine_merge_conflict_blocked_summary(task: &mut Task) {
    if task.status != TaskStatus::Blocked || task.blocked_reason.as_deref() != Some("merge_conflict") {
        return;
    }
    if task.blocked_status_summary.is_none() {
        return;
    }
    let for_revision_surface = task.kind == TaskKind::Revision;
    let detail = task.blocked_status_summary.as_ref().and_then(|s| s.detail.clone());
    let summary = merge_conflict_blocked_summary(task, detail, for_revision_surface);
    task.blocked_status_summary = Some(Box::new(summary));
}

fn merge_conflict_blocked_summary(
    task: &Task,
    detail: Option<String>,
    for_revision_surface: bool,
) -> StatusReasonSummary {
    let copy = merge_conflict_attempt_copy(task);
    let (tone, phrase, actor) = match copy {
        MergeConflictAttemptCopy::Resolving => ("pending", "Boss is resolving a merge conflict", NEXT_ACTOR_BOSS),
        MergeConflictAttemptCopy::Failed => ("attention", "conflict fix failed", NEXT_ACTOR_HUMAN),
        MergeConflictAttemptCopy::Neutral => ("attention", "merge conflict needs attention", NEXT_ACTOR_HUMAN),
    };
    let summary = if for_revision_surface {
        if tone == "attention" {
            format!("needs attention — {phrase}")
        } else {
            phrase.to_owned()
        }
    } else if copy == MergeConflictAttemptCopy::Resolving {
        phrase.to_owned()
    } else {
        format!("Blocked: {phrase}")
    };
    StatusReasonSummary::builder()
        .tone(tone)
        .summary(summary)
        .maybe_detail(detail)
        .next_actor(actor)
        .build()
}

fn classify_blocked_task(
    task: &Task,
    runtime: Option<&TaskRuntime>,
    gating_ids: Option<&[String]>,
    blocker_rows: &HashMap<String, BlockerRow>,
    walked: Option<&WaitRoot>,
    main_red_waits: &HashMap<String, CiMainRedWait>,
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
        Some(BLOCKED_REASON_WAITING_MAIN_CI) => {
            if let Some(wait) = main_red_waits.get(&task.id) {
                let short_sha = wait.failing_main_sha.get(..12).unwrap_or(&wait.failing_main_sha);
                let summary = format!("waiting for main to pass {}", wait.check_name);
                let detail_text = format!("main red: {} on {short_sha}", wait.check_name);
                let link_label = wait
                    .failing_main_build_url
                    .as_ref()
                    .map(|_| format!("Failing main build ({})", wait.check_name));
                return StatusReasonSummary::builder()
                    .tone("pending")
                    .summary(summary)
                    .detail(detail_text)
                    .next_actor(NEXT_ACTOR_EXTERNAL)
                    .maybe_link_url(wait.failing_main_build_url.clone())
                    .maybe_link_label(link_label)
                    .build();
            }
            let summary = detail
                .as_deref()
                .and_then(|d| d.strip_prefix("main red: "))
                .filter(|c| !c.is_empty())
                .map(|check| format!("waiting for main to pass {check}"))
                .unwrap_or_else(|| "waiting for main CI".to_owned());
            StatusReasonSummary::builder()
                .tone("pending")
                .summary(summary)
                .maybe_detail(detail)
                .next_actor(NEXT_ACTOR_EXTERNAL)
                .build()
        }
        Some("dependency") => {
            let mut rows = Vec::new();
            let mut missing_ids = Vec::new();
            for id in gating_ids.unwrap_or(&[]) {
                if let Some(row) = blocker_rows.get(id.as_str()) {
                    rows.push(row);
                } else {
                    missing_ids.push(id.clone());
                }
            }
            let blockers: Vec<_> = rows.iter().map(|row| row.to_ref(&task.product_id)).collect();
            if blockers.is_empty() && missing_ids.is_empty() && detail.is_none() {
                log_unknown_block_reason(task, runtime, "dependency_without_prereqs");
            }
            format_dependency_summary(&task.product_id, blockers, detail.as_deref(), &missing_ids, walked)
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
    wait_roots: &HashMap<String, WaitRoot>,
    main_red_waits: &HashMap<String, CiMainRedWait>,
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
                    wait_roots.get(&rev.id),
                    main_red_waits,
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
            .is_some_and(|st| matches!(st, ExecutionStatus::Running))
    });
    if unblocked.iter().any(|rev| {
        runtimes
            .get(rev.id.as_str())
            .is_some_and(|rt| rt.execution_status == Some(ExecutionStatus::WaitingHuman))
    }) {
        return StatusReasonSummary::builder()
            .tone("attention")
            .summary("Revision needs your answer")
            .next_actor(boss_protocol::NEXT_ACTOR_HUMAN)
            .build();
    }
    if any_running {
        return StatusReasonSummary::builder()
            .tone("progress")
            .summary("running")
            .next_actor(boss_protocol::NEXT_ACTOR_BOSS)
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
                    .next_actor(boss_protocol::NEXT_ACTOR_BOSS)
                    .build();
            }
            if reason == DISPATCH_WAIT_REASON_WAITING_DEPENDENCY
                && let Some(gating) = gating_by_item.get(&rev.id)
                && !gating.is_empty()
            {
                let blockers: Vec<WaitBlockerRef> = gating
                    .iter()
                    .filter_map(|id| blocker_rows.get(id.as_str()).map(|row| row.to_ref(&rev.product_id)))
                    .collect();
                let missing: Vec<String> = gating
                    .iter()
                    .filter(|id| !blocker_rows.contains_key(id.as_str()))
                    .cloned()
                    .collect();
                return format_dependency_summary(&rev.product_id, blockers, None, &missing, wait_roots.get(&rev.id));
            }
            if reason == DISPATCH_WAIT_REASON_UNCLASSIFIED {
                return StatusReasonSummary::builder()
                    .tone("pending")
                    .summary("waiting — reason unknown")
                    .next_actor(actor_for_wait_reason(reason).to_owned())
                    .dispatch_wait_reason(reason)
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
                    | DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION
                    | DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT
                    | DISPATCH_WAIT_REASON_KIRO_CONCURRENCY
                    | DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY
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
                let b_ref = row.to_ref(&rev.product_id);
                detail = Some(format_blocker_line(&b_ref, &rev.product_id));
                blockers.push(b_ref);
            }
            return StatusReasonSummary::builder()
                .tone(tone)
                .summary(label)
                .next_actor(
                    rt.next_actor
                        .clone()
                        .unwrap_or_else(|| actor_for_wait_reason(reason).to_owned()),
                )
                .dispatch_wait_reason(reason)
                .maybe_detail(detail)
                .blockers(blockers)
                .wait_chain(rt.wait_chain.clone())
                .build();
        }
    }

    StatusReasonSummary::builder()
        .tone("attention")
        .summary("Open the revision to start or resume it")
        .next_actor(boss_protocol::NEXT_ACTOR_HUMAN)
        .build()
}

/// Attach `blocked_status_summary` on every `status == blocked` card,
/// `unmet_prerequisites` on every non-terminal card with unmet `blocks`
/// prerequisites, and `in_progress_revision_status` on every chain-root card
/// with open revisions.
///
/// Unmet `blocks` prerequisites are discovered in one batched indexed query
/// (`deps::unmet_blocks_prereqs_batch`); blocker metadata is then loaded in one
/// batched query. Statement counts are recorded on `db.status_reason` when
/// `trace` is provided.
pub(crate) fn attach(
    conn: &Connection,
    tasks: &mut [Task],
    chores: &mut [Task],
    runtimes: &HashMap<&str, &TaskRuntime>,
    mut trace: Option<&mut PopulationTrace>,
) -> Result<()> {
    // 1. Build chain-root lookup for open revisions.
    let mut parent_lookup: HashMap<String, (TaskKind, Option<String>)> = HashMap::new();
    for t in tasks.iter().chain(chores.iter()) {
        parent_lookup.insert(t.id.clone(), (t.kind.clone(), t.parent_task_id.clone()));
    }
    let walk_to_root = |start: &str| -> Option<String> {
        let mut cur = start.to_owned();
        for _ in 0..20 {
            let (kind, parent_id) = parent_lookup.get(&cur)?;
            if *kind != TaskKind::Revision {
                return Some(cur);
            }
            cur = parent_id.clone()?;
        }
        None
    };

    // Group open revision indices by chain root.
    let mut open_revs_by_root: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, t) in tasks.iter().enumerate() {
        if t.kind == TaskKind::Revision
            && t.status.can_still_change_pr()
            && let Some(root_id) = walk_to_root(&t.id)
        {
            open_revs_by_root.entry(root_id).or_default().push(idx);
        }
    }

    // 2. Collect every item that needs gating prerequisite lookup, plus any
    //    blocker ids already named on open revisions' runtimes.
    let mut dep_item_ids: Vec<String> = Vec::new();
    let mut blocker_ids: Vec<String> = Vec::new();
    let mut main_red_ids: Vec<String> = Vec::new();
    let mut open_items: Vec<(&str, &TaskKind)> = Vec::new();
    for t in tasks.iter().chain(chores.iter()) {
        if !t.status.is_terminal() {
            open_items.push((t.id.as_str(), &t.kind));
        }
        if t.status == TaskStatus::Blocked && t.blocked_reason.as_deref() == Some("dependency") {
            dep_item_ids.push(t.id.clone());
        } else if t.status == TaskStatus::Blocked && t.blocked_reason.as_deref() == Some(BLOCKED_REASON_WAITING_MAIN_CI)
        {
            main_red_ids.push(t.id.clone());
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
    main_red_ids.sort();
    main_red_ids.dedup();

    let main_red_refs: Vec<&str> = main_red_ids.iter().map(String::as_str).collect();
    let main_red_waits = crate::ci_main_red_wait::active_waits_by_work_item(conn, &main_red_refs)?;

    let started = Instant::now();
    let counter = super::db_diagnostics::StatementCounter::install(conn);
    let unmet_by_item = deps::unmet_blocks_prereqs_batch(conn, &open_items)?;
    for prereqs in unmet_by_item.values() {
        blocker_ids.extend(prereqs.iter().cloned());
    }
    let needs_lookups = !dep_item_ids.is_empty() || !blocker_ids.is_empty();
    let (gating_by_item, blocker_rows, wait_roots) = if needs_lookups {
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
        let wait_roots = if dep_item_ids.is_empty() {
            HashMap::new()
        } else {
            let walk_refs: Vec<&str> = dep_item_ids.iter().map(String::as_str).collect();
            resolve_among(conn, &walk_refs)?
        };
        (gating_by_item, blocker_rows, wait_roots)
    } else {
        (HashMap::new(), HashMap::new(), HashMap::new())
    };
    let query_count = counter.total();
    if (needs_lookups || query_count > 0)
        && let Some(trace) = trace.as_mut()
    {
        trace.record_nplus1(
            segment::DB_STATUS_REASON,
            elapsed_ms(started),
            dep_item_ids.len() + unmet_by_item.len(),
            query_count,
        );
    }

    // 3. Compute `in_progress_revision_status` for chain roots before mutating
    //    `tasks` / `chores`.
    let mut root_rev_summaries: HashMap<String, StatusReasonSummary> = HashMap::new();
    for (root_id, rev_indices) in &open_revs_by_root {
        let revs: Vec<&Task> = rev_indices.iter().map(|&idx| &tasks[idx]).collect();
        let summary = summarize_open_revisions(
            &revs,
            runtimes,
            &gating_by_item,
            &blocker_rows,
            &wait_roots,
            &main_red_waits,
        );
        root_rev_summaries.insert(root_id.clone(), summary);
    }

    // 4. Populate `blocked_status_summary`, `unmet_prerequisites`, and
    //    `in_progress_revision_status`.
    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        if task.status == TaskStatus::Blocked {
            task.blocked_status_summary = Some(Box::new(classify_blocked_task(
                task,
                runtimes.get(task.id.as_str()).copied(),
                gating_by_item.get(&task.id).map(Vec::as_slice),
                &blocker_rows,
                wait_roots.get(&task.id),
                &main_red_waits,
                false,
            )));
        } else {
            task.blocked_status_summary = None;
        }
        task.unmet_prerequisites = if task.status.is_terminal() {
            Vec::new()
        } else {
            unmet_by_item
                .get(&task.id)
                .map(|ids| {
                    ids.iter()
                        .map(|id| {
                            blocker_rows
                                .get(id.as_str())
                                .map(|row| row.to_ref(&task.product_id))
                                .unwrap_or_else(|| {
                                    WaitBlockerRef::builder()
                                        .work_item_id(id)
                                        .product_id(&task.product_id)
                                        .kind(if id.starts_with("proj_") { "project" } else { "task" })
                                        .title(id)
                                        .status("unknown")
                                        .state_label("unknown")
                                        .build()
                                })
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        task.in_progress_revision_status = root_rev_summaries.remove(&task.id).map(Box::new);
    }
    Ok(())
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
        BLOCKED_REASON_WAITING_MAIN_CI,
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
        crate::bg_cross_product_target::BLOCKED_REASON_REPO_MISMATCH,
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
            "Waiting on isse#259 'Add parser support': in review (your move)"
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
            "Waiting on isse#259 'Add parser support': in review (your move)"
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
            Some("Waiting on isse#259 'Add parser support': in review (your move)")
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
            let holds = super::super::unscheduled_wait::review_attention_holds_among(
                &conn,
                &[&full.id, &revision.id, &eligible.id],
                &chain_roots(&conn, &[&full.id, &revision.id, &eligible.id]).unwrap(),
            )
            .unwrap();
            assert_eq!(holds.capacity, HashSet::from([full.id.clone(), revision.id.clone()]));
            conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&revision.id])
                .unwrap();
        }

        let tree = db.get_work_tree(&product.id).unwrap();
        let full_rt = tree.task_runtimes.iter().find(|r| r.work_item_id == full.id).unwrap();
        // A leftover capacity marker with no admission candidate is not a
        // reservation. This root is waiting on merge, not a queued review.
        assert_eq!(full_rt.dispatch_wait_reason.as_deref(), Some("awaiting_merge"));
        assert!(
            full_rt
                .dispatch_wait_label
                .as_deref()
                .is_none_or(|label| !label.contains("review pool full")),
            "{}",
            full_rt.dispatch_wait_label.clone().unwrap_or_default()
        );
        let full_card = tree.chores.iter().find(|c| c.id == full.id).unwrap();
        let full_nav = full_card.navigator.as_ref().and_then(|n| n.root.as_ref());
        assert!(
            full_nav.is_none_or(|nav| !nav.reason_label.contains("review reservation")),
            "{}",
            full_nav.map(|nav| nav.reason_label.as_str()).unwrap_or_default()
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
            Some("Waiting on isse#259 'Add parser support': CI running (external)")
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
            "Waiting on isse#259 'Add parser support': CI running (external)"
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
            "Waiting on isse#259 'Add parser support': in merge queue, position 3 (external)"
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
            Some("Waiting on isse#259 'Add parser support': in merge queue, position 3 (external)")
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
            Some("awaiting gatekeeper decision")
        );
        assert_eq!(
            blocked.summary,
            "Waiting on 'Needs a decision': awaiting gatekeeper decision (your move)"
        );
        assert!(!blocked.blockers[0].state_label.as_deref().unwrap().contains("unknown"));
    }

    const MERGE_CONFLICT_PR: &str = "https://github.com/brianduff/isse/pull/4797";

    fn blocked_merge_conflict_chore(db: &WorkDb, name: &str) -> (Product, Task) {
        let product = make_product(db, name);
        let item = make_chore(db, &product.id, name);
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'in_review', pr_url = ?2, pr_mergeable_state = 'conflicting',
                        ci_required_state = 'success' WHERE id = ?1",
                params![&item.id, MERGE_CONFLICT_PR],
            )
            .unwrap();
        }
        db.mark_chore_blocked_merge_conflict(&item.id, MERGE_CONFLICT_PR)
            .unwrap();
        (product, item)
    }

    fn insert_conflict_attempt(
        db: &WorkDb,
        product_id: &str,
        work_item_id: &str,
        id: &str,
        status: &str,
        revision_task_id: Option<&str>,
    ) {
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO conflict_resolutions
                     (id, product_id, work_item_id, pr_url, pr_number, head_branch, base_branch,
                      status, revision_task_id, created_at, finished_at)
                 VALUES (?1, ?2, ?3, ?4, 4797, 'feature', 'main', ?5, ?6, '100',
                         CASE WHEN ?5 IN ('failed', 'abandoned') THEN '110' ELSE NULL END)",
                rusqlite::params![
                    id,
                    product_id,
                    work_item_id,
                    MERGE_CONFLICT_PR,
                    status,
                    revision_task_id
                ],
            )
            .unwrap();
    }

    fn parent_card(db: &WorkDb, product_id: &str, chore_id: &str) -> Task {
        db.get_work_tree(product_id)
            .unwrap()
            .chores
            .into_iter()
            .find(|c| c.id == chore_id)
            .unwrap()
    }

    #[test]
    fn merge_conflict_subtitle_and_review_reason_follow_attempt_state() {
        // Pending attempt, no revision task: Boss is still resolving.
        let db = WorkDb::open_in_memory().unwrap();
        let (product, item) = blocked_merge_conflict_chore(&db, "Pending without revision");
        insert_conflict_attempt(&db, &product.id, &item.id, "crz_pending", "pending", None);
        let card = parent_card(&db, &product.id, &item.id);
        assert_eq!(
            card.blocked_status_summary.as_ref().map(|s| s.summary.as_str()),
            Some("Boss is resolving a merge conflict")
        );
        assert_eq!(
            card.review_blocked_reason.as_deref(),
            Some("Boss is resolving a merge conflict")
        );
        assert!(
            !card
                .review_blocked_reason
                .as_deref()
                .unwrap_or_default()
                .contains("retry"),
            "{}",
            card.review_blocked_reason.clone().unwrap_or_default()
        );

        // Running attempt with a live revision: still resolving.
        let db = WorkDb::open_in_memory().unwrap();
        let (product, item) = blocked_merge_conflict_chore(&db, "Running conflict fix");
        let revision = make_revision(&db, &item.id, "Resolve merge conflict against main");
        {
            let conn = db.connect().unwrap();
            conn.execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&revision.id])
                .unwrap();
        }
        insert_conflict_attempt(&db, &product.id, &item.id, "crz_running", "running", Some(&revision.id));
        let card = parent_card(&db, &product.id, &item.id);
        assert_eq!(
            card.blocked_status_summary.as_ref().map(|s| s.summary.as_str()),
            Some("Boss is resolving a merge conflict")
        );
        assert_eq!(
            card.review_blocked_reason.as_deref(),
            Some("Boss is resolving a merge conflict")
        );

        // Failed attempt with no live fix: failed copy and retry.
        let db = WorkDb::open_in_memory().unwrap();
        let (product, item) = blocked_merge_conflict_chore(&db, "Failed conflict fix");
        insert_conflict_attempt(&db, &product.id, &item.id, "crz_failed", "failed", None);
        let card = parent_card(&db, &product.id, &item.id);
        assert_eq!(
            card.blocked_status_summary.as_ref().map(|s| s.summary.as_str()),
            Some("Blocked: conflict fix failed")
        );
        let reason = card.review_blocked_reason.as_deref().unwrap();
        assert!(reason.contains("conflict fix failed"), "{reason}");
        assert!(reason.contains("request merge to retry the conflict fix"), "{reason}");
    }

    #[test]
    fn waiting_main_ci_projects_wait_reason_and_failing_main_build_link() {
        let db = WorkDb::open_in_memory().unwrap();
        let product = make_product(&db, "MainRed");
        let parent = make_chore(&db, &product.id, "Unrelated PR");
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/brianduff/isse/pull/77', ci_required_state = 'fail' WHERE id = ?1",
                [&parent.id],
            )
            .unwrap();
        }
        let rev = make_revision(&db, &parent.id, "Fix bazel-build-test");
        let exec = db
            .create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(&rev.id)
                    .kind(boss_protocol::ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .repo_remote_url("https://github.com/brianduff/isse.git")
                    .pr_url("https://github.com/brianduff/isse/pull/77")
                    .build(),
            )
            .unwrap();
        let claim = boss_protocol::MainRedClaim {
            main_commit: "98d12bff94ab1234567890abcdef1234567890ab".to_owned(),
            check_name: "bazel-build-test".to_owned(),
        };
        db.record_main_red_wait(
            &exec.id,
            &claim,
            "brianduff/isse",
            "98d12bff94ab1234567890abcdef1234567890ab",
            Some("https://buildkite.com/brianduff/isse/builds/36089"),
            "Reproduces on unmodified main",
        )
        .unwrap();

        let tree = db.get_work_tree(&product.id).unwrap();
        let rev_card = tree.tasks.iter().find(|t| t.id == rev.id).unwrap();
        let rev_summary = rev_card.blocked_status_summary.as_ref().expect("rev summary");
        assert_eq!(rev_summary.tone, "pending");
        assert_eq!(rev_summary.summary, "waiting for main to pass bazel-build-test");
        assert_eq!(
            rev_summary.link_url.as_deref(),
            Some("https://buildkite.com/brianduff/isse/builds/36089")
        );
        assert_eq!(
            rev_summary.link_label.as_deref(),
            Some("Failing main build (bazel-build-test)")
        );

        let parent_card = tree.chores.iter().find(|t| t.id == parent.id).unwrap();
        let in_prog = parent_card
            .in_progress_revision_status
            .as_ref()
            .expect("parent reflects waiting revision");
        assert_eq!(in_prog.summary, "waiting for main to pass bazel-build-test");
        assert_eq!(
            in_prog.link_url.as_deref(),
            Some("https://buildkite.com/brianduff/isse/builds/36089")
        );
    }

    #[test]
    fn todo_backlog_chore_projects_unmet_prerequisites_and_clears_when_done() {
        let db = WorkDb::open_in_memory().unwrap();
        let product = make_product(&db, "UnmetPrereqs");
        let prereq = make_chore(&db, &product.id, "Ship schema migration");
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/brianduff/isse/pull/310' WHERE id = ?1",
                [&prereq.id],
            )
            .unwrap();
        }
        let backlog = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Migrate legacy audit rows")
                    .description("Runs after schema migration lands.")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        // Record the `blocks` edge while keeping the backlog item in `todo`
        // (autostart off, not deferred, no blocked_reason).
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at) VALUES (?1, ?2, 'blocks', '2026-12-14T12:00:00Z')",
                params![&backlog.id, &prereq.id],
            )
            .unwrap();

        let tree = db.get_work_tree(&product.id).unwrap();
        let card = tree.chores.iter().find(|c| c.id == backlog.id).unwrap();
        assert_eq!(card.status, TaskStatus::Todo);
        assert_eq!(card.blocked_reason, None);
        assert_eq!(card.blocked_status_summary, None);
        assert_eq!(card.unmet_prerequisites.len(), 1);
        assert_eq!(card.unmet_prerequisites[0].work_item_id, prereq.id);
        assert_eq!(card.unmet_prerequisites[0].title, "Ship schema migration");
        assert_eq!(card.unmet_prerequisites[0].status, "in_review");
        assert_eq!(card.unmet_prerequisites[0].state_label.as_deref(), Some("in review"));
        assert_eq!(
            card.unmet_prerequisites[0].pr_url.as_deref(),
            Some("https://github.com/brianduff/isse/pull/310")
        );
        assert_eq!(card.unmet_prerequisites[0].pr_label.as_deref(), Some("isse#310"));

        // Single-item projection (`get_work_item` / `boss task show`) must agree.
        let single = match db.get_work_item(&backlog.id).unwrap() {
            WorkItem::Chore(t) | WorkItem::Task(t) => t,
            other => panic!("expected chore, got {other:?}"),
        };
        assert_eq!(single.unmet_prerequisites, card.unmet_prerequisites);

        // Once the prerequisite finishes, `unmet_prerequisites` clears.
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&prereq.id])
            .unwrap();
        let done_tree = db.get_work_tree(&product.id).unwrap();
        let done_card = done_tree.chores.iter().find(|c| c.id == backlog.id).unwrap();
        assert_eq!(done_card.status, TaskStatus::Todo);
        assert!(done_card.unmet_prerequisites.is_empty());

        let done_single = match db.get_work_item(&backlog.id).unwrap() {
            WorkItem::Chore(t) | WorkItem::Task(t) => t,
            other => panic!("expected chore, got {other:?}"),
        };
        assert!(done_single.unmet_prerequisites.is_empty());
    }

    #[test]
    fn parked_queued_and_blocked_items_project_unmet_prerequisites() {
        let db = WorkDb::open_in_memory().unwrap();
        let product = make_product(&db, "UnmetAllStatuses");
        let prereq = make_chore(&db, &product.id, "Land base API");
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&prereq.id])
            .unwrap();

        let parked = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Parked follower")
                    .description("")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let queued = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Queued follower")
                    .description("")
                    .autostart(true)
                    .build(),
            )
            .unwrap();
        let blocked = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Blocked follower")
                    .description("")
                    .autostart(true)
                    .build(),
            )
            .unwrap();

        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET parked_at = '1765700000', parked_by = 'human', parked_via = 'direct' WHERE id = ?1",
                [&parked.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency', last_status_actor = 'engine' WHERE id = ?1",
                [&blocked.id],
            )
            .unwrap();
            for dep_id in [&parked.id, &queued.id, &blocked.id] {
                conn.execute(
                    "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at) VALUES (?1, ?2, 'blocks', '2026-12-14T12:00:00Z')",
                    params![dep_id, &prereq.id],
                )
                .unwrap();
            }
        }

        let tree = db.get_work_tree(&product.id).unwrap();
        let parked_card = tree.chores.iter().find(|c| c.id == parked.id).unwrap();
        assert_eq!(parked_card.status, TaskStatus::Todo);
        assert!(parked_card.parked_at.is_some());
        assert_eq!(parked_card.unmet_prerequisites.len(), 1);
        assert_eq!(parked_card.unmet_prerequisites[0].title, "Land base API");
        assert_eq!(parked_card.unmet_prerequisites[0].status, "active");

        let queued_card = tree.chores.iter().find(|c| c.id == queued.id).unwrap();
        assert_eq!(queued_card.status, TaskStatus::Todo);
        assert!(queued_card.autostart);
        assert_eq!(queued_card.unmet_prerequisites.len(), 1);
        assert_eq!(queued_card.unmet_prerequisites[0].work_item_id, prereq.id);

        // Blocked item retains its existing `blocked_status_summary` unchanged
        // while also exposing `unmet_prerequisites`.
        let blocked_card = tree.chores.iter().find(|c| c.id == blocked.id).unwrap();
        assert_eq!(blocked_card.status, TaskStatus::Blocked);
        let summary = blocked_card
            .blocked_status_summary
            .as_ref()
            .expect("blocked card keeps blocked_status_summary");
        assert!(
            summary.summary.contains("Land base API"),
            "expected blocked summary to name prerequisite, got: {}",
            summary.summary
        );
        assert_eq!(blocked_card.unmet_prerequisites.len(), 1);
        assert_eq!(blocked_card.unmet_prerequisites[0].work_item_id, prereq.id);
    }
}
