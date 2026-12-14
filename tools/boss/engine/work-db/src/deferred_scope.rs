//! Deferred-scope recording and audit-line parsing.
//!
//! Root cause (PR #765, recovered weeks later): a worker
//! legitimately narrowed its task's scope mid-execution — it wired part of
//! the brief and deferred the rest because it needed new data plumbing, not
//! just wiring. The only record of the deferred remainder was a prose
//! sentence in the PR body ending with a false "I've filed it as a
//! followup" — workers have no ability to write the taxonomy. Task
//! completion is binary (PR merged => done) and nothing reconciles delivered
//! scope against brief scope, so the remainder silently died until an
//! operator happened to notice weeks later.
//!
//! Live deferred scope is declared through `boss propose deferred-scope`
//! (applied by `proposal_apply::apply_deferred_scope`) with a required
//! explicit classification:
//! - `later`: coherent, worker-executable later work, stored in
//!   [`crate::candidate_tasks`] and triaged by [`crate::candidate_review`]
//!   before any task can be created (retaining unfinished origin-chain gating
//!   when kept and accepted).
//! - `blocked`: work prevented here by missing access, credentials,
//!   hardware/environment, an owner decision, or another external constraint,
//!   recorded in [`crate::origin_gaps`] (opening one compact decision request
//!   on the origin for `owner_decision` blockers) without ever creating a work
//!   item, candidate, or execution.
//!
//! Historical deferred-scope follow-ups and `work_attention_items` conversions
//! (`convert_attention_in_tx`, `migrate_open_attentions`) remain untouched.
//!
//! [`detect_deferred_scope_items`] parses those engine-written
//! `[deferred-scope]` lines back out of stored text (such as work item
//! descriptions and attention bodies). Parsing is permissive: a line missing
//! a required field is still reported (with a parse warning) rather than
//! dropped, and matching requires a line whose trimmed content starts with
//! the marker prefix — not a substring scan — so prose that merely mentions
//! the format never trips it.

use anyhow::{Context, Result, bail};
use boss_engine_utils::quoted_field::extract_quoted;
use boss_protocol::{
    CREATED_VIA_DEFERRED_SCOPE_PREFIX, CreateChoreInput, DeferredScopeBlockerKind, DeferredScopeCategory,
    DeferredScopeProposalPayload, Task, TaskKind, WorkAttentionItem,
};
use rusqlite::{Connection, params};

/// `[deferred-scope]` marker prefix.
pub use boss_engine_storage_values::audit_text::DEFERRED_SCOPE_MARKER;

pub use boss_engine_storage_values::attention_kinds::DEFERRED_SCOPE_ATTENTION_KIND;

/// Source-key prefix written to `candidate_origins.source_key` for `later`
/// deferred-scope declarations so candidate acceptance and review-finding
/// provenance can distinguish deferral candidates from optional follow-ups.
pub const DEFERRAL_CANDIDATE_SOURCE_PREFIX: &str = "deferred-scope:";
const DEFERRAL_CANDIDATE_FINDING_SEP: &str = ":finding:";

pub(crate) fn deferral_candidate_source_key(proposal_id: &str, finding_id: Option<&str>) -> String {
    match finding_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(finding) => {
            format!("{DEFERRAL_CANDIDATE_SOURCE_PREFIX}{proposal_id}{DEFERRAL_CANDIDATE_FINDING_SEP}{finding}")
        }
        None => format!("{DEFERRAL_CANDIDATE_SOURCE_PREFIX}{proposal_id}"),
    }
}

pub(crate) fn is_deferral_candidate_source_key(source_key: &str) -> bool {
    source_key.starts_with(DEFERRAL_CANDIDATE_SOURCE_PREFIX)
}

pub(crate) fn deferral_source_proposal_and_finding(source_key: &str) -> Option<(&str, Option<&str>)> {
    let rest = source_key.strip_prefix(DEFERRAL_CANDIDATE_SOURCE_PREFIX)?;
    match rest.split_once(DEFERRAL_CANDIDATE_FINDING_SEP) {
        Some((proposal_id, finding_id)) => Some((proposal_id, Some(finding_id))),
        None => Some((rest, None)),
    }
}

/// Collapse whitespace and strip double quotes so a `[deferred-scope]` marker
/// stays a single well-formed line.
pub(crate) use boss_protocol::sanitize_marker_field;

/// Historical marker for legacy test fixtures.
#[cfg(test)]
fn marker_line(summary: &str, reason: &str) -> String {
    DeferredScopeProposalPayload::builder()
        .summary(summary)
        .reason(reason)
        .build()
        .marker_line()
}

/// Historical marker naming one review finding in legacy test fixtures.
#[cfg(test)]
pub(crate) fn finding_marker_line(summary: &str, reason: &str, finding_id: &str) -> String {
    boss_protocol::DeferredScopeProposalPayload::builder()
        .summary(summary)
        .reason(reason)
        .finding(finding_id)
        .build()
        .marker_line()
}

/// The review finding named by the first `[deferred-scope]` marker in `text`.
pub(crate) fn marker_finding_id(text: &str) -> Option<String> {
    let item = detect_deferred_scope_items(text).into_iter().next()?;
    let rest = item.marker_line.strip_prefix(DEFERRED_SCOPE_MARKER)?;
    extract_quoted(rest, "finding").map(str::to_owned)
}

pub(crate) const MIGRATE_ATTENTIONS_ID: &str = "20261207_0015_migrate_deferred_scope_attentions";

/// How a deferred-scope follow-up starts its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FollowupStart {
    /// A live declaration (proposal, Stop marker, attention conversion, or
    /// scope disposition): enters the ordinary deferred-scope triage hold,
    /// then autostarts once the origin chain is done if the coordinator
    /// releases it.
    Live,
    /// A data migration: held for owner review in Backlog with autostart off
    /// and the existing deferred/awaiting-approval hold on. A migration can
    /// convert many historical rows in one startup, so it must never create
    /// dispatchable work en masse.
    Migration,
}

/// One `[deferred-scope]` marker parsed from stored audit text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeferredScopeItem {
    /// The marker line verbatim (trimmed), e.g.
    /// `[deferred-scope] summary="…" reason="…"`.
    pub marker_line: String,
    /// `None` when both fields parsed cleanly. `Some(problem)` when
    /// `summary=`/`reason=` is missing or malformed — the item is still
    /// reported (never silently dropped), just flagged so the coordinator
    /// knows to read it by hand.
    pub parse_warning: Option<String>,
}

impl DeferredScopeItem {
    pub fn is_well_formed(&self) -> bool {
        self.parse_warning.is_none()
    }
}

/// Scan `text` (such as engine-written work item description audit lines) for
/// every line beginning with [`DEFERRED_SCOPE_MARKER`]. Returns one
/// [`DeferredScopeItem`] per matching line, in document order.
pub fn detect_deferred_scope_items(text: &str) -> Vec<DeferredScopeItem> {
    text.lines()
        .filter_map(|raw| {
            let line = raw.trim();
            line.strip_prefix(DEFERRED_SCOPE_MARKER).map(|rest| DeferredScopeItem {
                marker_line: line.to_owned(),
                parse_warning: validate_deferred_scope_fields(rest),
            })
        })
        .collect()
}

/// Parsed fields of a classified `[deferred-scope]` marker line.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ClassifiedDeferredScopeMarker {
    pub category: DeferredScopeCategory,
    pub blocker_kind: Option<DeferredScopeBlockerKind>,
    pub unblock_condition: Option<String>,
    pub summary: String,
    pub reason: String,
    pub finding: Option<String>,
}

/// Parse and validate a classified `[deferred-scope]` marker line.
///
/// Rejects markers missing `category="later"|"blocked"`, `blocked` markers
/// missing `blocker_kind="…"` or `unblock="…"`, `later` markers carrying
/// `blocked`-only fields, or markers missing `summary="…"` / `reason="…"`.
/// Never guesses a category from `reason`.
pub fn parse_classified_marker(marker_line: &str) -> std::result::Result<ClassifiedDeferredScopeMarker, String> {
    let trimmed = marker_line.trim();
    let rest = trimmed
        .strip_prefix(DEFERRED_SCOPE_MARKER)
        .ok_or_else(|| format!("marker must start with `{DEFERRED_SCOPE_MARKER}`"))?;
    let mut problems = Vec::new();
    let category = match extract_quoted(rest, "category") {
        Some(raw) => match raw.parse::<DeferredScopeCategory>() {
            Ok(cat) => Some(cat),
            Err(err) => {
                problems.push(err);
                None
            }
        },
        None => {
            problems.push("category= missing (expected `later` or `blocked`)".to_owned());
            None
        }
    };
    let raw_blocker_kind = extract_quoted(rest, "blocker_kind");
    let raw_unblock = extract_quoted(rest, "unblock").map(str::trim).filter(|s| !s.is_empty());
    let (blocker_kind, unblock_condition) = match category {
        Some(DeferredScopeCategory::Later) => {
            if raw_blocker_kind.is_some() {
                problems.push("blocker_kind= is only valid when category=\"blocked\"".to_owned());
            }
            if extract_quoted(rest, "unblock").is_some() {
                problems.push("unblock= is only valid when category=\"blocked\"".to_owned());
            }
            (None, None)
        }
        Some(DeferredScopeCategory::Blocked) => {
            let kind = match raw_blocker_kind {
                Some(raw) => match raw.parse::<DeferredScopeBlockerKind>() {
                    Ok(parsed) => Some(parsed),
                    Err(err) => {
                        problems.push(err);
                        None
                    }
                },
                None => {
                    problems.push(
                        "blocker_kind= missing for category=\"blocked\" (expected access, credentials, hardware_environment, owner_decision, or other)"
                            .to_owned(),
                    );
                    None
                }
            };
            let unblock = match raw_unblock {
                Some(val) => Some(val.to_owned()),
                None => {
                    problems.push("unblock= missing or empty for category=\"blocked\"".to_owned());
                    None
                }
            };
            (kind, unblock)
        }
        None => (None, None),
    };
    let summary = match extract_quoted(rest, "summary").map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => Some(s.to_owned()),
        None => {
            problems.push("summary= missing or not a non-empty double-quoted string".to_owned());
            None
        }
    };
    let reason = match extract_quoted(rest, "reason").map(str::trim).filter(|s| !s.is_empty()) {
        Some(r) => Some(r.to_owned()),
        None => {
            problems.push("reason= missing or not a non-empty double-quoted string".to_owned());
            None
        }
    };
    if !problems.is_empty() {
        return Err(problems.join("; "));
    }
    Ok(ClassifiedDeferredScopeMarker {
        category: category.expect("checked above"),
        blocker_kind,
        unblock_condition,
        summary: summary.expect("checked above"),
        reason: reason.expect("checked above"),
        finding: extract_quoted(rest, "finding")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    })
}

/// Historical markers require summary and reason. Markers with a category
/// additionally satisfy the classified contract, including blocker kind and
/// unblock condition for blocked declarations.
fn validate_deferred_scope_fields(rest: &str) -> Option<String> {
    if !rest.contains("category=") {
        let missing: Vec<_> = ["summary", "reason"]
            .into_iter()
            .filter(|key| extract_quoted(rest, key).is_none_or(|value| value.trim().is_empty()))
            .map(|key| format!("{key}= missing or empty"))
            .collect();
        return (!missing.is_empty()).then(|| missing.join("; "));
    }
    parse_classified_marker(&format!("{DEFERRED_SCOPE_MARKER} {}", rest.trim())).err()
}

/// Extract `(summary, reason)` from a `[deferred-scope]` marker line's
/// quoted fields, e.g. for prefilling the followup task created by
/// `boss_engine::app::attentions::handle_create_task_from_deferred_scope_attention`.
/// `None` for a field that's missing or malformed — mirrors
/// [`validate_deferred_scope_fields`]'s leniency: a malformed marker still
/// yields whatever DID parse instead of nothing. Accepts the line with or
/// without its `[deferred-scope]` prefix.
pub fn summary_and_reason(marker_line: &str) -> (Option<String>, Option<String>) {
    let rest = marker_line.strip_prefix(DEFERRED_SCOPE_MARKER).unwrap_or(marker_line);
    (
        extract_quoted(rest, "summary").map(str::to_owned),
        extract_quoted(rest, "reason").map(str::to_owned),
    )
}

/// Render the `[deferred-scope]` audit line appended to a work item's
/// description when a deferral is applied. `epoch` is unix seconds.
/// `item.marker_line`'s own `[deferred-scope]` prefix is stripped before
/// formatting so the resulting line carries the tag exactly once (e.g.
/// `[deferred-scope] epoch 1700000000: summary="…" reason="…"`), matching
/// the grep-able `[engine-reconcile] epoch …: …` convention used by
/// reconciliation ledger entries (and legacy description audit lines).
pub fn render_audit_line(epoch: i64, item: &DeferredScopeItem) -> String {
    let fields = item
        .marker_line
        .strip_prefix(DEFERRED_SCOPE_MARKER)
        .unwrap_or(item.marker_line.as_str())
        .trim();
    format!("\n{DEFERRED_SCOPE_MARKER} epoch {epoch}: {fields}")
}

/// Create an engine-owned follow-up for an unclassified (legacy) deferral.
pub(crate) fn create_followup_in_tx(
    conn: &Connection,
    pending: Option<&mut crate::event_publish::PendingEvents>,
    execution_id: &str,
    provenance_id: &str,
    marker_line: &str,
) -> Result<Task> {
    create_followup_in_tx_with_start(
        conn,
        pending,
        execution_id,
        provenance_id,
        marker_line,
        FollowupStart::Live,
    )
}

pub(crate) fn finding_followup_id(conn: &Connection, execution_id: &str, marker_line: &str) -> Result<Option<String>> {
    let Some(finding_id) = marker_finding_id(marker_line) else {
        return Ok(None);
    };
    let execution = crate::query_execution(conn, execution_id)?.context("execution missing")?;
    let source_id = &execution.work_item_id;
    let root_id = crate::chain_helpers::chain_root(conn, source_id)?;
    let prefix = format!("{CREATED_VIA_DEFERRED_SCOPE_PREFIX}{root_id}:{source_id}:%");
    let mut stmt = conn.prepare(
        "SELECT id, description FROM tasks
         WHERE deleted_at IS NULL AND status != 'archived' AND created_via LIKE ?1",
    )?;
    let followups = stmt
        .query_map([prefix], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(followups
        .into_iter()
        .find(|(_, description)| marker_finding_id(description).as_deref() == Some(finding_id.as_str()))
        .map(|(id, _)| id))
}

/// Create a follow-up with an explicit [`FollowupStart`]. Data migrations pass
/// [`FollowupStart::Migration`] so every item they create is held for owner
/// review; live callers keep [`FollowupStart::Live`] and the ordinary
/// deferred-scope triage hold.
fn create_followup_in_tx_with_start(
    conn: &Connection,
    pending: Option<&mut crate::event_publish::PendingEvents>,
    execution_id: &str,
    provenance_id: &str,
    marker_line: &str,
    start: FollowupStart,
) -> Result<Task> {
    let execution =
        crate::query_execution(conn, execution_id)?.with_context(|| format!("unknown execution: {execution_id}"))?;
    let source_task = crate::query_task(conn, &execution.work_item_id)?
        .with_context(|| format!("unknown source work item: {}", execution.work_item_id))?;
    let root_id = crate::chain_helpers::chain_root(conn, &source_task.id)?;
    let root_task = if root_id == source_task.id {
        Some(source_task.clone())
    } else {
        crate::query_task(conn, &root_id)?
    };
    let origin_task = root_task.as_ref().unwrap_or(&source_task);

    let (summary, reason) = summary_and_reason(marker_line);
    let parse_warning_line = detect_deferred_scope_items(marker_line)
        .into_iter()
        .next()
        .and_then(|parsed| parsed.parse_warning)
        .map(|w| format!("**Parse warning:** {w}\n\n"))
        .unwrap_or_default();
    let summary_text = summary
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "(summary not parseable — see marker below)".to_owned());
    let reason_text = reason
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "(reason not parseable — see marker below)".to_owned());

    let trimmed_summary = summary_text.trim();
    let name = if trimmed_summary.starts_with("Deferred: ") {
        crate::workitems::truncate_chars(trimmed_summary, 110)
    } else {
        format!("Deferred: {}", crate::workitems::truncate_chars(trimmed_summary, 100))
    };

    let pr_url = source_task
        .pr_url
        .clone()
        .or_else(|| root_task.as_ref().and_then(|t| t.pr_url.clone()));
    let pr_number = pr_url
        .as_deref()
        .and_then(boss_github::pr_url::pr_number_from_url)
        .map(|n| n as i64);
    let pr_line = pr_url
        .as_deref()
        .map(|url| format!("**Originating PR:** {url}\n\n"))
        .unwrap_or_default();
    let origin_label = origin_task
        .short_id
        .map(|n| format!("T{n} ({})", origin_task.id))
        .unwrap_or_else(|| origin_task.id.clone());
    let via_revision = if source_task.id != origin_task.id {
        format!(" via revision {}", source_task.id)
    } else {
        String::new()
    };
    let description = format!(
        "Deferred scope from {origin_label}{via_revision} (\"{origin_name}\").\n\n\
         {pr_line}\
         {parse_warning_line}\
         **Deferred:** {summary_text}\n\n\
         **Reason:** {reason_text}\n\n\
         ---\n\
         Recorded by execution `{execution_id}` (`{provenance_id}`).\n\n\
         Marker (verbatim):\n\n```\n{marker_line}\n```",
        origin_name = origin_task.name,
    );

    let kind_override = pr_number.is_some().then_some(TaskKind::Followup);
    let depends_on = crate::dep_helpers::unfinished_origin_dependency(conn, &source_task.id)?;
    let created_via = format!(
        "{CREATED_VIA_DEFERRED_SCOPE_PREFIX}{root_id}:{}:{execution_id}:{provenance_id}",
        source_task.id
    );
    let repo_remote_url = origin_task
        .repo_remote_url
        .clone()
        .or_else(|| source_task.repo_remote_url.clone());
    let (autostart, deferred, triage) = match start {
        // Live declarations use the ordinary deferred-scope triage hold;
        // the coordinator's START verdict is what enables autostart.
        FollowupStart::Live => (false, false, true),
        // Migration rows are held with the deferred/Backlog hold, which
        // predates the triage schema this migration cannot depend on.
        FollowupStart::Migration => (false, true, false),
    };

    let new_task = crate::insert_chore_in_tx(
        conn,
        CreateChoreInput::builder()
            .product_id(origin_task.product_id.clone())
            .name(name)
            .maybe_description(Some(description))
            .autostart(autostart)
            .deferred(deferred)
            .created_via(created_via)
            .force_duplicate(true)
            .maybe_priority(Some(crate::critical_priority::inherited_priority(
                &origin_task.priority,
            )))
            .maybe_repo_remote_url(repo_remote_url)
            .maybe_kind_override(kind_override)
            .maybe_origin_task_short_id(origin_task.short_id)
            .maybe_origin_pr_number(pr_number)
            .depends_on(depends_on)
            .build(),
    )?;

    if triage {
        crate::deferred_scope_triage::hold_in_tx(conn, &new_task, &root_id, marker_line)?;
    }

    if let Some(pending) = pending {
        crate::stage_task_board_change(pending, conn, &new_task.id)?;
        if root_task.is_some() {
            crate::stage_task_board_change(pending, conn, &root_id)?;
        }
    }

    crate::query_task(conn, &new_task.id)?.with_context(|| format!("missing follow-up after insert: {}", new_task.id))
}

/// Convert an open `deferred_scope` row in `work_attention_items` into an
/// engine-owned follow-up work item inside `conn`.
pub(crate) fn convert_attention_in_tx(
    conn: &Connection,
    pending: Option<&mut crate::event_publish::PendingEvents>,
    attention_id: &str,
) -> Result<(WorkAttentionItem, Task)> {
    convert_attention_in_tx_with_start(conn, pending, attention_id, FollowupStart::Live)
}

/// Convert an open `deferred_scope` row with an explicit [`FollowupStart`].
/// The live UI/CLI conversion path keeps [`FollowupStart::Live`]; the data
/// migration uses [`FollowupStart::Migration`] so historical rows land held
/// for owner review instead of becoming dispatchable together.
fn convert_attention_in_tx_with_start(
    conn: &Connection,
    pending: Option<&mut crate::event_publish::PendingEvents>,
    attention_id: &str,
    start: FollowupStart,
) -> Result<(WorkAttentionItem, Task)> {
    let attention = crate::query_attention_item(conn, attention_id)?
        .with_context(|| format!("unknown attention item: {attention_id}"))?;
    if attention.kind != DEFERRED_SCOPE_ATTENTION_KIND {
        bail!(
            "attention item {attention_id} is not a deferred_scope item (kind = {})",
            attention.kind
        );
    }
    if attention.status != "open" {
        bail!(
            "attention item {attention_id} is not open (status = {})",
            attention.status
        );
    }
    let execution_id = attention
        .execution_id
        .as_deref()
        .with_context(|| format!("deferred_scope attention item {attention_id} has no execution_id"))?;
    let marker_line = detect_deferred_scope_items(&attention.body_markdown)
        .into_iter()
        .next()
        .map(|parsed| parsed.marker_line)
        .unwrap_or_else(|| attention.body_markdown.clone());

    let new_task = create_followup_in_tx_with_start(conn, pending, execution_id, attention_id, &marker_line, start)?;

    let now = crate::now_string();
    conn.execute(
        "UPDATE work_attention_items
         SET status = 'converted', resolved_at = ?2, converted_task_id = ?3
         WHERE id = ?1",
        params![attention_id, now, new_task.id],
    )?;
    let updated = crate::query_attention_item(conn, attention_id)?
        .with_context(|| format!("missing attention item after update: {attention_id}"))?;
    Ok((updated, new_task))
}

/// Migrate all existing unresolved (`status = 'open'`) `deferred_scope`
/// attention rows into engine-owned follow-up work items.
///
/// This is a data migration, not a live declaration: it can convert years of
/// history in one startup, so every item is created held for owner review
/// ([`FollowupStart::Migration`] — Backlog, autostart off, deferred), never
/// dispatchable by the migration or the reconcile pass that follows it.
pub(crate) fn migrate_open_attentions(conn: &Connection) -> Result<()> {
    let ids: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT ai.id
             FROM work_attention_items ai
             JOIN work_executions we ON we.id = ai.execution_id
             JOIN tasks t ON t.id = we.work_item_id
             JOIN products p ON p.id = t.product_id
             WHERE ai.kind = ?1
               AND ai.status = 'open'
               AND t.deleted_at IS NULL
             ORDER BY ai.created_at ASC, ai.id ASC",
        )?;
        stmt.query_map([DEFERRED_SCOPE_ATTENTION_KIND], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    for id in ids {
        conn.execute_batch("SAVEPOINT migrate_deferred_scope_row")?;
        // This migration predates the deferred-scope triage schema, so it
        // uses the older deferred/Backlog hold instead of triage holds.
        match convert_attention_in_tx_with_start(conn, None, &id, FollowupStart::Migration) {
            Ok(_) => conn.execute_batch("RELEASE migrate_deferred_scope_row")?,
            Err(error) => {
                conn.execute_batch("ROLLBACK TO migrate_deferred_scope_row; RELEASE migrate_deferred_scope_row")?;
                tracing::warn!(attention_id = %id, %error, "Leaving unconvertible deferred scope attention open");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_well_formed_deferred_scope() {
        let text = "Some prose.\n\n\
                    [deferred-scope] category=\"later\" summary=\"wiring for the third data source\" reason=\"needs a new ingestion pipeline\"\n";
        let items = detect_deferred_scope_items(text);
        assert_eq!(items.len(), 1);
        assert!(items[0].is_well_formed(), "warning: {:?}", items[0].parse_warning);
        assert_eq!(
            items[0].marker_line,
            "[deferred-scope] category=\"later\" summary=\"wiring for the third data source\" reason=\"needs a new ingestion pipeline\""
        );
    }

    #[test]
    fn historical_marker_is_well_formed_but_not_classified() {
        let legacy = "[deferred-scope] summary=\"wiring for the third data source\" reason=\"needs Buildkite access\"";
        let err = parse_classified_marker(legacy).expect_err("category-less marker must be rejected");
        assert!(err.contains("category= missing"), "error: {err}");

        let items = detect_deferred_scope_items(legacy);
        assert_eq!(items.len(), 1);
        assert!(items[0].is_well_formed());
        assert!(items[0].parse_warning.is_none());
    }

    #[test]
    fn blocked_marker_requires_blocker_kind_and_unblock_condition() {
        let missing = "[deferred-scope] category=\"blocked\" summary=\"live check\" reason=\"no credentials\"";
        let err = parse_classified_marker(missing).expect_err("blocked marker without kind/unblock must fail");
        assert!(err.contains("blocker_kind="), "error: {err}");
        assert!(err.contains("unblock="), "error: {err}");

        let valid = "[deferred-scope] category=\"blocked\" blocker_kind=\"credentials\" unblock=\"Provide staging API key\" summary=\"live check\" reason=\"no credentials\" finding=\"C2\"";
        let parsed = parse_classified_marker(valid).expect("valid blocked marker");
        assert_eq!(parsed.category, DeferredScopeCategory::Blocked);
        assert_eq!(parsed.blocker_kind, Some(DeferredScopeBlockerKind::Credentials));
        assert_eq!(parsed.unblock_condition.as_deref(), Some("Provide staging API key"));
        assert_eq!(parsed.finding.as_deref(), Some("C2"));
    }

    #[test]
    fn detects_malformed_deferred_scope_as_an_item_with_warning() {
        let text = "I'm done for now.\n\n[deferred-scope]\n";
        let items = detect_deferred_scope_items(text);
        assert_eq!(items.len(), 1);
        assert!(!items[0].is_well_formed());
        let warning = items[0].parse_warning.as_deref().unwrap();
        assert!(warning.contains("summary"), "warning: {warning}");
        assert!(warning.contains("reason"), "warning: {warning}");
    }

    #[test]
    fn missing_reason_only_flags_reason() {
        let text = "[deferred-scope] category=\"later\" summary=\"foo\"\n";
        let items = detect_deferred_scope_items(text);
        assert_eq!(items.len(), 1);
        assert!(!items[0].is_well_formed());
        let warning = items[0].parse_warning.as_deref().unwrap();
        assert!(warning.contains("reason"));
        assert!(!warning.contains("summary= missing"));
        assert!(!warning.contains("category= missing"));
    }

    #[test]
    fn detects_multiple_items_in_order() {
        let text =
            "[deferred-scope] summary=\"a\" reason=\"ra\"\nmore text\n[deferred-scope] summary=\"b\" reason=\"rb\"\n";
        let items = detect_deferred_scope_items(text);
        assert_eq!(items.len(), 2);
        assert!(items[0].marker_line.contains("\"a\""));
        assert!(items[1].marker_line.contains("\"b\""));
    }

    #[test]
    fn prose_mentioning_the_marker_does_not_trip_detection() {
        let text = "I considered emitting [deferred-scope] but decided to deliver everything.";
        assert!(detect_deferred_scope_items(text).is_empty());
    }

    #[test]
    fn no_markers_returns_empty() {
        assert!(detect_deferred_scope_items("## Summary\nDelivered everything asked.\n").is_empty());
    }

    #[test]
    fn empty_text_returns_empty() {
        assert!(detect_deferred_scope_items("").is_empty());
    }

    #[test]
    fn renders_audit_line_with_the_tag_exactly_once() {
        let item = DeferredScopeItem {
            marker_line: "[deferred-scope] summary=\"a\" reason=\"b\"".to_owned(),
            parse_warning: None,
        };
        let line = render_audit_line(1_700_000_000, &item);
        assert_eq!(line, "\n[deferred-scope] epoch 1700000000: summary=\"a\" reason=\"b\"");
        assert_eq!(line.matches("[deferred-scope]").count(), 1);
    }

    #[test]
    fn summary_and_reason_extracts_both_fields() {
        let (summary, reason) = summary_and_reason(
            "[deferred-scope] summary=\"wiring for the third data source\" reason=\"needs a new pipeline\"",
        );
        assert_eq!(summary.as_deref(), Some("wiring for the third data source"));
        assert_eq!(reason.as_deref(), Some("needs a new pipeline"));
    }

    #[test]
    fn summary_and_reason_tolerates_a_missing_field() {
        let (summary, reason) = summary_and_reason("[deferred-scope] summary=\"only this\"");
        assert_eq!(summary.as_deref(), Some("only this"));
        assert_eq!(reason, None);
    }

    #[test]
    fn summary_and_reason_accepts_the_line_without_its_prefix() {
        let (summary, reason) = summary_and_reason("summary=\"a\" reason=\"b\"");
        assert_eq!(summary.as_deref(), Some("a"));
        assert_eq!(reason.as_deref(), Some("b"));
    }

    #[test]
    fn legacy_marker_helpers_delegate_to_protocol_formatter_and_roundtrip() {
        let summary = "  wire \"third\"\n\tdata   source ";
        let reason = "needs\n\"new\"  pipeline";
        let finding = "  F-9 \"scope\"\tcheck ";

        let plain = marker_line(summary, reason);
        let expected_plain = DeferredScopeProposalPayload {
            category: None,
            blocker_kind: None,
            question: None,
            unblock_condition: None,
            finding: None,
            summary: summary.to_owned(),
            reason: reason.to_owned(),
        }
        .marker_line();
        assert_eq!(plain, expected_plain);

        let with_finding = finding_marker_line(summary, reason, finding);
        let expected_with_finding = DeferredScopeProposalPayload {
            category: None,
            blocker_kind: None,
            question: None,
            unblock_condition: None,
            finding: Some(finding.to_owned()),
            summary: summary.to_owned(),
            reason: reason.to_owned(),
        }
        .marker_line();
        assert_eq!(with_finding, expected_with_finding);

        let parsed = detect_deferred_scope_items(&with_finding);
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].is_well_formed(), "warning: {:?}", parsed[0].parse_warning);
        let (parsed_summary, parsed_reason) = summary_and_reason(&parsed[0].marker_line);
        assert_eq!(parsed_summary.as_deref(), Some("wire 'third' data source"));
        assert_eq!(parsed_reason.as_deref(), Some("needs 'new' pipeline"));
        assert_eq!(
            marker_finding_id(&parsed[0].marker_line).as_deref(),
            Some("F-9 'scope' check")
        );
    }
}
