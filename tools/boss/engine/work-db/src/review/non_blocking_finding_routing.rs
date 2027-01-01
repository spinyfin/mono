//! Persisted routing of non-blocking automated PR review findings into either
//! a revision on the open PR or a dependent follow-up after merge.

use crate::task_status_audit::WriteAttribution;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::*;
use boss_protocol::{
    CreateRevisionInput, ExecutionKind, ExecutionStatus, NonBlockingFindingDestination, NonBlockingFindingRouteAction,
    NonBlockingFindingRouteRef, NonBlockingReviewRoutingRejectionReason, NonBlockingReviewRoutingSummary,
    ReasoningMode, ReviewVerdictProposalPayload, SelectableReviewFinding, TaskKind, TaskStatus,
};

#[cfg(test)]
#[path = "non_blocking_finding_routing_tests.rs"]
mod tests;

pub(crate) const MIGRATION_ID: &str = "20261214_1930_non_blocking_review_finding_routes";

/// `created_via` prefix for destinations minted by non-blocking finding
/// routing. The remaining segments are `{verdict_id}:{action}:{subset_hash}`
/// (plus an optional `:rN` retry suffix when the base key is already used by
/// an abandoned destination), so consumers must not treat the whole suffix as
/// a proposal/execution id.
pub(crate) const NON_BLOCKING_CREATED_VIA_PREFIX: &str = "pr_review:non_blocking:";

/// The destination is live work: neither tombstoned nor archived. Archived
/// destinations count as abandoned, matching soft-deleted ones.
const ACTIVE_ROUTE_DESTINATION_SQL: &str = "t.deleted_at IS NULL AND t.status != 'archived' AND t.archived_at IS NULL";
const ABANDONED_ROUTE_DESTINATION_SQL: &str =
    "(t.deleted_at IS NOT NULL OR t.status = 'archived' OR t.archived_at IS NOT NULL)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NonBlockingCreatedVia<'a> {
    pub verdict_id: &'a str,
}

pub(crate) fn parse_non_blocking_created_via(created_via: &str) -> Option<NonBlockingCreatedVia<'_>> {
    let rest = created_via.strip_prefix(NON_BLOCKING_CREATED_VIA_PREFIX)?;
    let mut segments = rest.split(':');
    let verdict_id = segments.next().filter(|segment| !segment.is_empty())?;
    // The second segment is the routing action; the verdict id is the only
    // part consumers need, but consuming it keeps the shape explicit.
    let _action = segments.next().and_then(NonBlockingFindingRouteAction::parse);
    Some(NonBlockingCreatedVia { verdict_id })
}

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pr_review_finding_routes (
             verdict_id TEXT NOT NULL REFERENCES pr_review_verdicts(id) ON DELETE CASCADE,
             finding_id TEXT NOT NULL,
             action TEXT NOT NULL CHECK (action IN ('fix_in_pr', 'follow_up_after_merge')),
             destination_task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
             chain_root_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
             routed_at TEXT NOT NULL,
             routed_by TEXT NOT NULL,
             PRIMARY KEY (verdict_id, finding_id)
         );
         CREATE INDEX IF NOT EXISTS idx_pr_review_finding_routes_dest
             ON pr_review_finding_routes(destination_task_id);
         CREATE INDEX IF NOT EXISTS idx_pr_review_finding_routes_root
             ON pr_review_finding_routes(chain_root_id, destination_task_id);
         CREATE TRIGGER IF NOT EXISTS board_review_epoch_finding_route_insert
         AFTER INSERT ON pr_review_finding_routes
         BEGIN
             INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (NEW.chain_root_id, 1)
             ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         END;
         CREATE TRIGGER IF NOT EXISTS board_review_epoch_finding_route_update
         AFTER UPDATE ON pr_review_finding_routes
         BEGIN
             INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (NEW.chain_root_id, 1)
             ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
             INSERT INTO board_review_epoch(work_item_id, epoch)
             SELECT OLD.chain_root_id, 1 WHERE OLD.chain_root_id IS NOT NEW.chain_root_id
             ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         END;
         CREATE TRIGGER IF NOT EXISTS board_review_epoch_finding_route_delete
         AFTER DELETE ON pr_review_finding_routes
         BEGIN
             INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (OLD.chain_root_id, 1)
             ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         END;",
    )?;
    Ok(())
}

/// Inputs for routing all or selected non-blocking review findings.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct RouteNonBlockingFindingsInput {
    pub work_item_id: String,
    pub verdict_id: String,
    pub head_sha: Option<String>,
    pub finding_ids: Option<Vec<String>>,
    pub action: NonBlockingFindingRouteAction,
    pub actor: String,
    pub provenance: Option<String>,
}

/// Committed result of routing non-blocking review findings.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct RouteNonBlockingFindingsOutcome {
    pub work_item_id: String,
    pub chain_root_id: String,
    pub product_id: String,
    pub verdict_id: String,
    pub head_sha: String,
    pub action: NonBlockingFindingRouteAction,
    pub routed_finding_ids: Vec<String>,
    pub already_routed_finding_ids: Vec<String>,
    pub destinations: Vec<NonBlockingFindingDestination>,
    pub summary: NonBlockingReviewRoutingSummary,
    pub created_work_item_id: Option<String>,
}

/// Read-only view of selectable non-blocking findings and their current routes.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct NonBlockingReviewFindingsView {
    pub work_item_id: String,
    pub chain_root_id: String,
    pub verdict_id: String,
    pub head_sha: String,
    pub pr_url: Option<String>,
    pub total_count: u32,
    pub routed_count: u32,
    pub remaining_count: u32,
    pub findings: Vec<SelectableReviewFinding>,
    pub destinations: Vec<NonBlockingFindingDestination>,
}

/// Typed domain refusal returned without partial writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NonBlockingRoutingRejection {
    pub reason: NonBlockingReviewRoutingRejectionReason,
    pub message: String,
}

impl NonBlockingRoutingRejection {
    fn new(reason: NonBlockingReviewRoutingRejectionReason, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for NonBlockingRoutingRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for NonBlockingRoutingRejection {}

#[derive(Debug, bon::Builder)]
#[builder(on(String, into))]
struct VerdictRow {
    id: String,
    work_item_id: String,
    head_sha: Option<String>,
    findings_count: i64,
    revision_warranted: bool,
    gate_outcome: String,
    proposal_id: Option<String>,
    held_back_finding_ids_json: String,
}

#[derive(Debug, Clone)]
struct ResolvedFinding {
    id: String,
    legacy_identity: bool,
    finding: boss_pr_review::ConsolidatedFinding,
}

#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
struct StoredRouteRow {
    finding_id: String,
    action: NonBlockingFindingRouteAction,
    destination_task_id: String,
    routed_at: String,
    destination_kind: TaskKind,
    destination_title: String,
    destination_status: TaskStatus,
}

fn load_pr_head_sha(conn: &Connection, task_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT NULLIF(pr_head_sha, '') FROM tasks WHERE id = ?1",
            params![task_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

fn confidence_label(confidence: &boss_pr_review::ReviewFindingConfidence) -> &'static str {
    match confidence {
        boss_pr_review::ReviewFindingConfidence::High => "high",
        boss_pr_review::ReviewFindingConfidence::Medium => "medium",
        boss_pr_review::ReviewFindingConfidence::Low => "low",
    }
}

fn load_verdict_row(conn: &Connection, verdict_id: &str) -> Result<Option<VerdictRow>> {
    Ok(conn
        .query_row(
            "SELECT id, work_item_id, head_sha, findings_count, revision_warranted,
                    gate_outcome, proposal_id, COALESCE(held_back_finding_ids_json, '[]')
             FROM pr_review_verdicts
             WHERE id = ?1",
            params![verdict_id],
            |row| {
                Ok(VerdictRow {
                    id: row.get(0)?,
                    work_item_id: row.get(1)?,
                    head_sha: row.get(2)?,
                    findings_count: row.get(3)?,
                    revision_warranted: row.get::<_, i64>(4)? != 0,
                    gate_outcome: row.get(5)?,
                    proposal_id: row.get(6)?,
                    held_back_finding_ids_json: row.get(7)?,
                })
            },
        )
        .optional()?)
}

fn load_current_head_verdict_id(conn: &Connection, root_id: &str, head_sha: &str) -> Result<Option<String>> {
    let sql = format!(
        "{}
         SELECT rv.id FROM pr_review_verdicts rv
         JOIN family f ON f.id = rv.work_item_id AND f.root = ?1
         WHERE rv.head_sha = ?2
           AND rv.gate_outcome IN ({})
         ORDER BY rv.created_at DESC, rv.id DESC
         LIMIT 1",
        crate::review_badge::review_family_cte("?1", crate::review_badge::ReviewKey::Owner),
        crate::review_verdicts::INFORMATIVE_GATE_OUTCOMES
            .iter()
            .map(|o| format!("'{o}'"))
            .collect::<Vec<_>>()
            .join(","),
    );
    Ok(conn
        .query_row(&sql, params![root_id, head_sha], |row| row.get(0))
        .optional()?)
}

fn load_excluded_scope_decisions(
    conn: &Connection,
    chain_root_id: &str,
    proposal_id: &str,
) -> Result<(HashSet<String>, HashSet<String>)> {
    let mut excluded_keys = crate::review_scope_gate::suppressed_keys_for_cycle(conn, chain_root_id, None)?;
    let mut excluded_proposal_ids = HashSet::new();
    let mut stmt = conn.prepare(
        "SELECT finding_id, finding_key
         FROM pr_review_scope_decisions
         WHERE work_item_id = ?1 AND proposal_id = ?2",
    )?;
    let rows = stmt.query_map(params![chain_root_id, proposal_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (finding_id, finding_key) = row?;
        excluded_proposal_ids.insert(finding_id);
        excluded_keys.insert(finding_key);
    }
    Ok((excluded_keys, excluded_proposal_ids))
}

fn load_verdict_payload_and_findings(
    conn: &Connection,
    chain_root_id: &str,
    verdict: &VerdictRow,
) -> Result<std::result::Result<(boss_pr_review::SupervisorVerdict, Vec<ResolvedFinding>), NonBlockingRoutingRejection>>
{
    let Some(proposal_id) = verdict.proposal_id.as_deref().filter(|id| !id.is_empty()) else {
        return Ok(Err(NonBlockingRoutingRejection::new(
            NonBlockingReviewRoutingRejectionReason::LegacyVerdictUnsupported,
            "this legacy review verdict has no structured findings payload and cannot be routed per finding",
        )));
    };
    let raw_payload: Option<String> = conn
        .query_row(
            "SELECT payload_json FROM worker_proposals
             WHERE id = ?1 AND kind = 'review_verdict' AND state = 'applied'",
            params![proposal_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw_payload) = raw_payload else {
        return Ok(Err(NonBlockingRoutingRejection::new(
            NonBlockingReviewRoutingRejectionReason::LegacyVerdictUnsupported,
            "review verdict proposal payload is unavailable",
        )));
    };
    let payload: ReviewVerdictProposalPayload = serde_json::from_str(&raw_payload)?;
    let parsed: boss_pr_review::SupervisorVerdict = serde_json::from_value(payload.verdict)?;
    let held_back: HashSet<String> = serde_json::from_str(&verdict.held_back_finding_ids_json).unwrap_or_default();
    let (excluded_scope_keys, excluded_scope_ids) = load_excluded_scope_decisions(conn, chain_root_id, proposal_id)?;

    let with_ids = parsed
        .findings
        .iter()
        .filter(|f| f.id.as_deref().is_some_and(|id| !id.trim().is_empty()))
        .count();
    let legacy_identity = if with_ids == 0 {
        true
    } else if with_ids == parsed.findings.len() {
        false
    } else {
        return Ok(Err(NonBlockingRoutingRejection::new(
            NonBlockingReviewRoutingRejectionReason::LegacyVerdictUnsupported,
            "review verdict contains mixed explicit and missing finding identities",
        )));
    };

    let mut seen = HashSet::new();
    let mut resolved = Vec::with_capacity(parsed.findings.len());
    for (idx, mut finding) in parsed.findings.clone().into_iter().enumerate() {
        let id = if legacy_identity {
            format!("legacy-{}", idx + 1)
        } else {
            finding.id.clone().expect("checked non-empty").trim().to_owned()
        };
        if !seen.insert(id.clone()) {
            return Ok(Err(NonBlockingRoutingRejection::new(
                NonBlockingReviewRoutingRejectionReason::LegacyVerdictUnsupported,
                format!("review verdict contains duplicate finding id `{id}`"),
            )));
        }
        if held_back.contains(&id) {
            continue;
        }
        if finding.scope_expanding {
            let key = crate::review_scope_gate::finding_identity_key(&finding.file, &finding.title);
            if excluded_scope_keys.contains(&key) || excluded_scope_ids.contains(&id) {
                continue;
            }
        }
        finding.id = Some(id.clone());
        resolved.push(ResolvedFinding {
            id,
            legacy_identity,
            finding,
        });
    }
    if resolved.is_empty() {
        return Ok(Err(NonBlockingRoutingRejection::new(
            NonBlockingReviewRoutingRejectionReason::NotNonBlockingReview,
            "review verdict has no eligible non-blocking findings to route",
        )));
    }
    Ok(Ok((parsed, resolved)))
}

fn map_stored_route_row(row: &rusqlite::Row<'_>, offset: usize) -> rusqlite::Result<StoredRouteRow> {
    let action_raw: String = row.get(offset + 1)?;
    let kind_raw: String = row.get(offset + 4)?;
    let status_raw: String = row.get(offset + 6)?;
    let action = NonBlockingFindingRouteAction::parse(&action_raw).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            offset + 1,
            rusqlite::types::Type::Text,
            format!("unknown route action: {action_raw}").into(),
        )
    })?;
    Ok(StoredRouteRow {
        finding_id: row.get(offset)?,
        action,
        destination_task_id: row.get(offset + 2)?,
        routed_at: row.get(offset + 3)?,
        destination_kind: parse_text_column::<TaskKind>(offset + 4, &kind_raw)?,
        destination_title: row.get(offset + 5)?,
        destination_status: parse_text_column::<TaskStatus>(offset + 6, &status_raw)?,
    })
}

/// One query for all route-row consumers so the mutation's dedup and the badge
/// summary agree on which destinations count as routed.
fn query_route_rows(conn: &Connection, verdict_ids: &[&str]) -> Result<Vec<(String, StoredRouteRow)>> {
    if verdict_ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = (1..=verdict_ids.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT r.verdict_id, r.finding_id, r.action, r.destination_task_id, r.routed_at,
                t.kind, t.name, t.status
         FROM pr_review_finding_routes r
         JOIN tasks t ON t.id = r.destination_task_id
         WHERE r.verdict_id IN ({placeholders})
           AND {ACTIVE_ROUTE_DESTINATION_SQL}
         ORDER BY r.verdict_id ASC, r.routed_at ASC, r.destination_task_id ASC, r.finding_id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(verdict_ids.iter().copied()), |row| {
        Ok((row.get::<_, String>(0)?, map_stored_route_row(row, 1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn load_routes_for_verdict(conn: &Connection, verdict_id: &str) -> Result<Vec<StoredRouteRow>> {
    Ok(query_route_rows(conn, &[verdict_id])?
        .into_iter()
        .map(|(_, route)| route)
        .collect())
}

fn build_destinations(
    routes: &[StoredRouteRow],
    filter_ids: Option<&HashSet<&str>>,
    created_destination_id: Option<&str>,
) -> Vec<NonBlockingFindingDestination> {
    let mut order: Vec<String> = Vec::new();
    let mut by_dest: HashMap<String, NonBlockingFindingDestination> = HashMap::new();
    for route in routes {
        if let Some(allowed) = filter_ids
            && !allowed.contains(route.finding_id.as_str())
        {
            continue;
        }
        let entry = by_dest.entry(route.destination_task_id.clone()).or_insert_with(|| {
            order.push(route.destination_task_id.clone());
            NonBlockingFindingDestination::builder()
                .work_item_id(&route.destination_task_id)
                .action(route.action)
                .kind(route.destination_kind.clone())
                .title(&route.destination_title)
                .status(route.destination_status.clone())
                .finding_ids(Vec::new())
                .created(created_destination_id == Some(route.destination_task_id.as_str()))
                .build()
        });
        entry.finding_ids.push(route.finding_id.clone());
    }
    order.into_iter().filter_map(|id| by_dest.remove(&id)).collect()
}

fn build_summary(
    verdict_id: &str,
    head_sha: &str,
    total_count: u32,
    routes: &[StoredRouteRow],
) -> NonBlockingReviewRoutingSummary {
    let destinations = build_destinations(routes, None, None);
    let routed_count = u32::try_from(
        routes
            .iter()
            .map(|r| r.finding_id.as_str())
            .collect::<HashSet<_>>()
            .len(),
    )
    .unwrap_or(u32::MAX)
    .min(total_count);
    let remaining_count = total_count.saturating_sub(routed_count);
    NonBlockingReviewRoutingSummary::builder()
        .verdict_id(verdict_id)
        .head_sha(head_sha)
        .total_count(total_count)
        .routed_count(routed_count)
        .remaining_count(remaining_count)
        .destinations(destinations)
        .build()
}

/// Batch-fetch persisted routing summaries for badge projection, keyed by `verdict_id`.
pub(crate) fn fetch_routing_summaries_for_verdicts(
    conn: &Connection,
    verdicts: &[(String, String, u32)],
) -> Result<HashMap<String, NonBlockingReviewRoutingSummary>> {
    if verdicts.is_empty() {
        return Ok(HashMap::new());
    }
    let mut seen_verdicts: HashSet<&str> = HashSet::with_capacity(verdicts.len());
    let mut unique_verdicts: Vec<(&str, &str, u32)> = Vec::with_capacity(verdicts.len());
    for (verdict_id, head_sha, total_count) in verdicts {
        if seen_verdicts.insert(verdict_id.as_str()) {
            unique_verdicts.push((verdict_id.as_str(), head_sha.as_str(), *total_count));
        }
    }
    let ids: Vec<&str> = unique_verdicts.iter().map(|(id, _, _)| *id).collect();
    let mut grouped: HashMap<String, Vec<StoredRouteRow>> = HashMap::new();
    for (verdict_id, route) in query_route_rows(conn, &ids)? {
        grouped.entry(verdict_id).or_default().push(route);
    }
    let mut out = HashMap::with_capacity(unique_verdicts.len());
    for (verdict_id, head_sha, fallback_total_count) in unique_verdicts {
        let raw_routes = grouped.get(verdict_id).map(Vec::as_slice).unwrap_or(&[]);
        let (effective_total, filtered_routes): (u32, Vec<StoredRouteRow>) =
            if let Some(verdict) = load_verdict_row(conn, verdict_id)? {
                let root_id = chain_root(conn, &verdict.work_item_id)?;
                match load_verdict_payload_and_findings(conn, &root_id, &verdict)? {
                    Ok((_, resolved)) => {
                        let eligible_ids: HashSet<&str> = resolved.iter().map(|rf| rf.id.as_str()).collect();
                        let total = u32::try_from(resolved.len()).unwrap_or(u32::MAX);
                        let routes = raw_routes
                            .iter()
                            .filter(|r| eligible_ids.contains(r.finding_id.as_str()))
                            .cloned()
                            .collect();
                        (total, routes)
                    }
                    Err(rej) if rej.reason == NonBlockingReviewRoutingRejectionReason::NotNonBlockingReview => {
                        (0, Vec::new())
                    }
                    Err(_) => (fallback_total_count, raw_routes.to_vec()),
                }
            } else {
                (fallback_total_count, raw_routes.to_vec())
            };
        out.insert(
            verdict_id.to_owned(),
            build_summary(verdict_id, head_sha, effective_total, &filtered_routes),
        );
    }
    Ok(out)
}

/// Look up assigned finding IDs for a destination work item created via
/// non-blocking review finding routing. Used by `review_outcomes.rs` so
/// partial subsets require outcomes for only their assigned findings.
pub(crate) fn routed_assignment_for_work_item(
    conn: &Connection,
    work_item_id: &str,
) -> Result<Option<(String, BTreeSet<String>)>> {
    let mut stmt = conn.prepare(
        "SELECT verdict_id, finding_id
         FROM pr_review_finding_routes
         WHERE destination_task_id = ?1
         ORDER BY finding_id ASC",
    )?;
    let rows = stmt.query_map(params![work_item_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut verdict_id: Option<String> = None;
    let mut finding_ids = BTreeSet::new();
    for row in rows {
        let (vid, fid) = row?;
        if let Some(ref existing) = verdict_id {
            anyhow::ensure!(
                existing == &vid,
                "multiple review verdicts routed into work item {work_item_id}"
            );
        } else {
            verdict_id = Some(vid);
        }
        finding_ids.insert(fid);
    }
    Ok(verdict_id.map(|vid| (vid, finding_ids)))
}

impl WorkDb {
    /// Routed finding ids assigned to `work_item_id`, when it was created by
    /// non-blocking finding routing. Used to scope a routed revision's
    /// review evidence to exactly the findings it owns.
    pub fn routed_review_finding_assignment(&self, work_item_id: &str) -> Result<Option<(String, BTreeSet<String>)>> {
        let conn = self.connect()?;
        routed_assignment_for_work_item(&conn, work_item_id)
    }
}

fn deterministic_subset_hash(ids: &[String]) -> u64 {
    let mut sorted = ids.to_vec();
    sorted.sort();
    let mut hash: u64 = 0xcbf29ce484222325;
    for id in sorted {
        for byte in id.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn validate_verdict_for_family(
    conn: &Connection,
    root: &Task,
    verdict: &VerdictRow,
    expected_head_sha: Option<&str>,
) -> Result<std::result::Result<String, NonBlockingRoutingRejection>> {
    let verdict_root = chain_root(conn, &verdict.work_item_id)?;
    if verdict_root != root.id {
        return Ok(Err(NonBlockingRoutingRejection::new(
            NonBlockingReviewRoutingRejectionReason::ForeignVerdict,
            format!(
                "review verdict {} belongs to a different PR family than {}",
                verdict.id, root.id
            ),
        )));
    }
    if verdict.gate_outcome != REVIEW_GATE_OUTCOME_COMPLETED_CLEAN
        || verdict.revision_warranted
        || verdict.findings_count <= 0
    {
        return Ok(Err(NonBlockingRoutingRejection::new(
            NonBlockingReviewRoutingRejectionReason::NotNonBlockingReview,
            format!(
                "review verdict {} is not a completed non-blocking review with findings (outcome={}, findings_count={})",
                verdict.id, verdict.gate_outcome, verdict.findings_count
            ),
        )));
    }
    let Some(verdict_head) = verdict.head_sha.as_deref().filter(|s| !s.is_empty()) else {
        return Ok(Err(NonBlockingRoutingRejection::new(
            NonBlockingReviewRoutingRejectionReason::StaleHead,
            format!("review verdict {} has no recorded reviewed head SHA", verdict.id),
        )));
    };
    if let Some(expected) = expected_head_sha.filter(|s| !s.is_empty())
        && expected != verdict_head
    {
        return Ok(Err(NonBlockingRoutingRejection::new(
            NonBlockingReviewRoutingRejectionReason::StaleHead,
            format!(
                "review verdict {} reviewed head {verdict_head}, which does not match expected head {expected}",
                verdict.id
            ),
        )));
    }
    let current_pr_head = load_pr_head_sha(conn, &root.id)?;
    if current_pr_head.as_deref() != Some(verdict_head) {
        return Ok(Err(NonBlockingRoutingRejection::new(
            NonBlockingReviewRoutingRejectionReason::StaleHead,
            format!(
                "review verdict {} reviewed head {verdict_head}, but the current PR head is {}",
                verdict.id,
                current_pr_head.as_deref().unwrap_or("<unknown>")
            ),
        )));
    }
    Ok(Ok(verdict_head.to_owned()))
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RoutingFaultInjection {
    None,
    /// Fail immediately after creating the destination work item / dependency / execution,
    /// before inserting any `pr_review_finding_routes` rows.
    AfterDestinationCreated,
    /// Fail after inserting the first `pr_review_finding_routes` row, before inserting
    /// remaining rows or committing.
    DuringRouteInsertion,
}

fn destination_is_abandoned(task: &Task) -> bool {
    task.deleted_at.is_some() || task.status == TaskStatus::Archived || task.archived_at.is_some()
}

fn unique_created_via_avoiding_abandoned(conn: &Connection, base: &str) -> Result<String> {
    if crate::review_findings_followup::existing_review_findings_work_item(conn, base)?
        .is_none_or(|t| !destination_is_abandoned(&t))
    {
        return Ok(base.to_owned());
    }
    for attempt in 2u64.. {
        let candidate = format!("{base}:r{attempt}");
        if crate::review_findings_followup::existing_review_findings_work_item(conn, &candidate)?
            .is_none_or(|t| !destination_is_abandoned(&t))
        {
            return Ok(candidate);
        }
    }
    unreachable!()
}

fn action_display_label(action: NonBlockingFindingRouteAction) -> &'static str {
    match action {
        NonBlockingFindingRouteAction::FixInPr => "fix in this PR",
        NonBlockingFindingRouteAction::FollowUpAfterMerge => "follow up after merge",
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Read structured selectable non-blocking review findings and their
    /// persisted routing state for a PR family.
    pub fn get_non_blocking_review_findings(
        &self,
        work_item_id: &str,
        verdict_id: Option<&str>,
    ) -> Result<std::result::Result<NonBlockingReviewFindingsView, NonBlockingRoutingRejection>> {
        let conn = self.connect()?;
        let Some(item) = query_task(&conn, work_item_id)?.filter(|t| t.deleted_at.is_none()) else {
            return Ok(Err(NonBlockingRoutingRejection::new(
                NonBlockingReviewRoutingRejectionReason::NotFound,
                format!("unknown work item: {work_item_id}"),
            )));
        };
        let root_id = chain_root(&conn, &item.id)?;
        let Some(root) = query_task(&conn, &root_id)?.filter(|t| t.deleted_at.is_none()) else {
            return Ok(Err(NonBlockingRoutingRejection::new(
                NonBlockingReviewRoutingRejectionReason::NotFound,
                format!("chain root {root_id} not found"),
            )));
        };
        let Some(pr_url) = root.pr_url.clone().filter(|u| !u.is_empty()) else {
            return Ok(Err(NonBlockingRoutingRejection::new(
                NonBlockingReviewRoutingRejectionReason::NoPr,
                format!("work item {} has no bound PR", root.id),
            )));
        };
        let resolved_verdict_id = match verdict_id.filter(|v| !v.trim().is_empty()) {
            Some(vid) => vid.trim().to_owned(),
            None => {
                let Some(current_head) = load_pr_head_sha(&conn, &root.id)? else {
                    return Ok(Err(NonBlockingRoutingRejection::new(
                        NonBlockingReviewRoutingRejectionReason::StaleHead,
                        format!("work item {} has no observed PR head SHA", root.id),
                    )));
                };
                match load_current_head_verdict_id(&conn, &root.id, &current_head)? {
                    Some(vid) => vid,
                    None => {
                        return Ok(Err(NonBlockingRoutingRejection::new(
                            NonBlockingReviewRoutingRejectionReason::NotFound,
                            format!("no completed review verdict found for current head {current_head}"),
                        )));
                    }
                }
            }
        };
        let Some(verdict) = load_verdict_row(&conn, &resolved_verdict_id)? else {
            return Ok(Err(NonBlockingRoutingRejection::new(
                NonBlockingReviewRoutingRejectionReason::NotFound,
                format!("unknown review verdict: {resolved_verdict_id}"),
            )));
        };
        let head_sha = match validate_verdict_for_family(&conn, &root, &verdict, None)? {
            Ok(sha) => sha,
            Err(rej) => return Ok(Err(rej)),
        };
        let (_, resolved_findings) = match load_verdict_payload_and_findings(&conn, &root.id, &verdict)? {
            Ok(v) => v,
            Err(rej) => return Ok(Err(rej)),
        };
        let routes = load_routes_for_verdict(&conn, &verdict.id)?;
        let route_by_finding: HashMap<&str, &StoredRouteRow> =
            routes.iter().map(|r| (r.finding_id.as_str(), r)).collect();
        let total_count = u32::try_from(resolved_findings.len()).unwrap_or(u32::MAX);
        let summary = build_summary(&verdict.id, &head_sha, total_count, &routes);
        let findings = resolved_findings
            .into_iter()
            .map(|rf| {
                let route = route_by_finding.get(rf.id.as_str()).map(|r| {
                    NonBlockingFindingRouteRef::builder()
                        .destination_task_id(&r.destination_task_id)
                        .action(r.action)
                        .destination_status(r.destination_status.clone())
                        .destination_title(&r.destination_title)
                        .routed_at(&r.routed_at)
                        .build()
                });
                let detail = rf.finding.detail_with_required_changes();
                SelectableReviewFinding::builder()
                    .id(rf.id)
                    .legacy_identity(rf.legacy_identity)
                    .severity(rf.finding.severity.as_str())
                    .category(rf.finding.category.as_str())
                    .confidence(confidence_label(&rf.finding.confidence))
                    .file(rf.finding.file)
                    .maybe_location(rf.finding.location)
                    .title(rf.finding.title)
                    .detail(detail)
                    .maybe_route(route)
                    .build()
            })
            .collect();
        Ok(Ok(NonBlockingReviewFindingsView {
            work_item_id: item.id,
            chain_root_id: root.id,
            verdict_id: verdict.id,
            head_sha,
            pr_url: Some(pr_url),
            total_count: summary.total_count,
            routed_count: summary.routed_count,
            remaining_count: summary.remaining_count,
            findings,
            destinations: summary.destinations,
        }))
    }

    /// Atomically validate and route all or selected non-blocking review
    /// findings into either a revision on the open PR (`FixInPr`) or a
    /// dependent follow-up after merge (`FollowUpAfterMerge`).
    pub fn route_non_blocking_review_findings(
        &self,
        input: RouteNonBlockingFindingsInput,
        pr_checker: &dyn PrStateChecker,
    ) -> Result<std::result::Result<RouteNonBlockingFindingsOutcome, NonBlockingRoutingRejection>> {
        self.route_non_blocking_review_findings_inner(
            input,
            pr_checker,
            #[cfg(test)]
            RoutingFaultInjection::None,
        )
    }

    #[cfg(test)]
    pub(crate) fn route_non_blocking_review_findings_with_fault(
        &self,
        input: RouteNonBlockingFindingsInput,
        pr_checker: &dyn PrStateChecker,
        fault: RoutingFaultInjection,
    ) -> Result<std::result::Result<RouteNonBlockingFindingsOutcome, NonBlockingRoutingRejection>> {
        self.route_non_blocking_review_findings_inner(input, pr_checker, fault)
    }

    fn route_non_blocking_review_findings_inner(
        &self,
        input: RouteNonBlockingFindingsInput,
        pr_checker: &dyn PrStateChecker,
        #[cfg(test)] fault: RoutingFaultInjection,
    ) -> Result<std::result::Result<RouteNonBlockingFindingsOutcome, NonBlockingRoutingRejection>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();

        let Some(item) = query_task(&tx, &input.work_item_id)?.filter(|t| t.deleted_at.is_none()) else {
            return Ok(Err(NonBlockingRoutingRejection::new(
                NonBlockingReviewRoutingRejectionReason::NotFound,
                format!("unknown work item: {}", input.work_item_id),
            )));
        };
        let root_id = chain_root(&tx, &item.id)?;
        let Some(root) = query_task(&tx, &root_id)?.filter(|t| t.deleted_at.is_none()) else {
            return Ok(Err(NonBlockingRoutingRejection::new(
                NonBlockingReviewRoutingRejectionReason::NotFound,
                format!("chain root {root_id} not found"),
            )));
        };
        let Some(pr_url) = root.pr_url.clone().filter(|u| !u.is_empty()) else {
            return Ok(Err(NonBlockingRoutingRejection::new(
                NonBlockingReviewRoutingRejectionReason::NoPr,
                format!("work item {} has no bound PR", root.id),
            )));
        };
        let Some(verdict) = load_verdict_row(&tx, &input.verdict_id)? else {
            return Ok(Err(NonBlockingRoutingRejection::new(
                NonBlockingReviewRoutingRejectionReason::NotFound,
                format!("unknown review verdict: {}", input.verdict_id),
            )));
        };
        let head_sha = match validate_verdict_for_family(&tx, &root, &verdict, input.head_sha.as_deref())? {
            Ok(sha) => sha,
            Err(rej) => return Ok(Err(rej)),
        };
        let current_verdict_id = load_current_head_verdict_id(&tx, &root.id, &head_sha)?;
        if current_verdict_id.as_deref() != Some(verdict.id.as_str()) {
            return Ok(Err(NonBlockingRoutingRejection::new(
                NonBlockingReviewRoutingRejectionReason::SupersededVerdict,
                match current_verdict_id.as_deref() {
                    Some(current) => format!(
                        "review verdict {} has been superseded by {current} for current head {head_sha}",
                        verdict.id
                    ),
                    None => format!(
                        "review verdict {} is no longer the current head's review verdict",
                        verdict.id
                    ),
                },
            )));
        }
        let (parsed_verdict, resolved_findings) = match load_verdict_payload_and_findings(&tx, &root.id, &verdict)? {
            Ok(v) => v,
            Err(rej) => return Ok(Err(rej)),
        };
        let finding_map: HashMap<&str, &ResolvedFinding> =
            resolved_findings.iter().map(|rf| (rf.id.as_str(), rf)).collect();
        let total_count = u32::try_from(resolved_findings.len()).unwrap_or(u32::MAX);

        let explicit_selection = input.finding_ids.is_some();
        let selected_ids: Vec<String> = match &input.finding_ids {
            Some(ids) => {
                if ids.is_empty() {
                    return Ok(Err(NonBlockingRoutingRejection::new(
                        NonBlockingReviewRoutingRejectionReason::EmptySelection,
                        "at least one finding id must be selected",
                    )));
                }
                let mut seen = HashSet::new();
                let mut normalized = Vec::with_capacity(ids.len());
                let mut unknown = Vec::new();
                for raw in ids {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() || !finding_map.contains_key(trimmed) {
                        unknown.push(raw.clone());
                    } else if seen.insert(trimmed.to_owned()) {
                        normalized.push(trimmed.to_owned());
                    }
                }
                if !unknown.is_empty() {
                    return Ok(Err(NonBlockingRoutingRejection::new(
                        NonBlockingReviewRoutingRejectionReason::InvalidFindingSelection,
                        format!("unknown or ineligible finding id(s): {}", unknown.join(", ")),
                    )));
                }
                normalized
            }
            None => resolved_findings.iter().map(|rf| rf.id.clone()).collect(),
        };

        let existing_routes = load_routes_for_verdict(&tx, &verdict.id)?;
        let existing_by_finding: BTreeMap<&str, &StoredRouteRow> =
            existing_routes.iter().map(|r| (r.finding_id.as_str(), r)).collect();

        let mut same_action_ids = Vec::new();
        let mut other_action_ids = Vec::new();
        let mut unassigned_ids = Vec::new();
        for fid in &selected_ids {
            match existing_by_finding.get(fid.as_str()) {
                Some(route) if route.action == input.action => same_action_ids.push(fid.clone()),
                Some(_) => other_action_ids.push(fid.clone()),
                None => unassigned_ids.push(fid.clone()),
            }
        }

        if explicit_selection && !other_action_ids.is_empty() {
            let other_label = match input.action {
                NonBlockingFindingRouteAction::FixInPr => {
                    action_display_label(NonBlockingFindingRouteAction::FollowUpAfterMerge)
                }
                NonBlockingFindingRouteAction::FollowUpAfterMerge => {
                    action_display_label(NonBlockingFindingRouteAction::FixInPr)
                }
            };
            return Ok(Err(NonBlockingRoutingRejection::new(
                NonBlockingReviewRoutingRejectionReason::ConflictingRoute,
                format!(
                    "finding(s) [{}] are already routed to {other_label} and cannot be rerouted to {}",
                    other_action_ids.join(", "),
                    action_display_label(input.action),
                ),
            )));
        }
        if !explicit_selection
            && unassigned_ids.is_empty()
            && same_action_ids.is_empty()
            && !other_action_ids.is_empty()
        {
            return Ok(Err(NonBlockingRoutingRejection::new(
                NonBlockingReviewRoutingRejectionReason::ConflictingRoute,
                format!(
                    "all eligible findings in verdict {} are already routed to the other action",
                    verdict.id
                ),
            )));
        }

        let created_work_item_id = if unassigned_ids.is_empty() {
            None
        } else {
            let mut subset_verdict = parsed_verdict.clone();
            subset_verdict.findings = unassigned_ids
                .iter()
                .map(|fid| finding_map[fid.as_str()].finding.clone())
                .collect();
            let origin = boss_pr_review::ReviewOrigin {
                pr_number: stored_pr_number(&pr_url),
            };
            let instructions = boss_pr_review::render_revision_instructions(&subset_verdict.to_review_result(), origin);
            let subset_hash = deterministic_subset_hash(&unassigned_ids);
            let base_created_via = format!(
                "{CREATED_VIA_PR_REVIEW_PREFIX}non_blocking:{}:{}:{subset_hash:016x}",
                verdict.id,
                input.action.as_str(),
            );
            let created_via = unique_created_via_avoiding_abandoned(&tx, &base_created_via)?;
            let created_task = match input.action {
                NonBlockingFindingRouteAction::FixInPr => {
                    let title = boss_pr_review::render_revision_title(origin, unassigned_ids.len());
                    let trigger =
                        crate::review_findings_followup::review_findings_trigger(&tx, &created_via, &root_id)?;
                    match crate::revision_helpers::assert_parent_revisable_and_insert_with_attribution(
                        &mut pending,
                        &tx,
                        CreateRevisionInput::builder()
                            .parent_task_id(&root_id)
                            .name(title)
                            .description(instructions)
                            .created_via(created_via)
                            .reasoning(ReasoningMode::Standard)
                            .build(),
                        pr_checker,
                        WriteAttribution {
                            actor: &input.actor,
                            provenance: input.provenance.as_deref(),
                        },
                        trigger,
                    ) {
                        Ok(task) => task,
                        Err(err) => {
                            if let Some(gate) = err.downcast_ref::<RevisionGateError>() {
                                let reason = match gate {
                                    RevisionGateError::NoPr { .. } => NonBlockingReviewRoutingRejectionReason::NoPr,
                                    RevisionGateError::Merged { .. } | RevisionGateError::ClosedUnmerged { .. } => {
                                        NonBlockingReviewRoutingRejectionReason::PrNotOpen
                                    }
                                };
                                return Ok(Err(NonBlockingRoutingRejection::new(reason, gate.to_string())));
                            }
                            return Err(err);
                        }
                    }
                }
                NonBlockingFindingRouteAction::FollowUpAfterMerge => {
                    if root.status == TaskStatus::Archived || root.archived_at.is_some() {
                        return Ok(Err(NonBlockingRoutingRejection::new(
                            NonBlockingReviewRoutingRejectionReason::NotFound,
                            format!("chain root {root_id} is archived and cannot receive routed follow-ups"),
                        )));
                    }
                    let title = format!(
                        "Follow up after merge: {}",
                        boss_pr_review::render_revision_title(origin, unassigned_ids.len())
                    );
                    let task = crate::review_findings_followup::insert_review_findings_followup(
                        &tx,
                        ReviewFindingsFollowupInsert::builder()
                            .product_id(&root.product_id)
                            .name(title)
                            .created_via(created_via)
                            .description(instructions)
                            .chain_root_id(&root_id)
                            .autostart(true)
                            .reasoning(ReasoningMode::Standard)
                            .depends_on(vec![root_id.clone()])
                            .build(),
                    )?;
                    let gated = !crate::work_dependencies::gating_prereqs_for(&tx, &task.id)?.is_empty();
                    if gated {
                        if task.autostart && !task.human_driven && task.deleted_at.is_none() {
                            reconcile_work_item_execution(
                                &tx,
                                &mut ExecutionReconcileResult::default(),
                                &task.id,
                                ExecutionKind::ChoreImplementation,
                                ExecutionStatus::WaitingDependency,
                            )?;
                        }
                    } else if task_accepts_execution(&task) {
                        reconcile_work_item_execution(
                            &tx,
                            &mut ExecutionReconcileResult::default(),
                            &task.id,
                            ExecutionKind::ChoreImplementation,
                            ExecutionStatus::Ready,
                        )?;
                    }
                    task
                }
            };

            #[cfg(test)]
            if fault == RoutingFaultInjection::AfterDestinationCreated {
                anyhow::bail!("injected fault after destination creation");
            }

            let now = now_string();
            for fid in &unassigned_ids {
                tx.execute(
                    &format!(
                        "DELETE FROM pr_review_finding_routes
                         WHERE verdict_id = ?1 AND finding_id = ?2
                           AND EXISTS (
                               SELECT 1 FROM tasks t
                               WHERE t.id = pr_review_finding_routes.destination_task_id
                                 AND {ABANDONED_ROUTE_DESTINATION_SQL}
                           )"
                    ),
                    params![verdict.id, fid],
                )?;
                tx.execute(
                    "INSERT INTO pr_review_finding_routes
                         (verdict_id, finding_id, action, destination_task_id, chain_root_id, routed_at, routed_by)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        verdict.id,
                        fid,
                        input.action.as_str(),
                        created_task.id,
                        root_id,
                        now,
                        input.actor,
                    ],
                )?;
                #[cfg(test)]
                if fault == RoutingFaultInjection::DuringRouteInsertion {
                    anyhow::bail!("injected fault during route insertion");
                }
            }
            Some(created_task.id)
        };

        let updated_routes = load_routes_for_verdict(&tx, &verdict.id)?;
        let requested_covered: HashSet<&str> = same_action_ids
            .iter()
            .chain(unassigned_ids.iter())
            .map(String::as_str)
            .collect();
        let destinations = build_destinations(
            &updated_routes,
            Some(&requested_covered),
            created_work_item_id.as_deref(),
        );
        let summary = build_summary(&verdict.id, &head_sha, total_count, &updated_routes);

        commit_and_publish(tx, pending, self.event_bus())?;

        Ok(Ok(RouteNonBlockingFindingsOutcome {
            work_item_id: item.id,
            chain_root_id: root_id,
            product_id: root.product_id,
            verdict_id: verdict.id,
            head_sha,
            action: input.action,
            routed_finding_ids: unassigned_ids,
            already_routed_finding_ids: same_action_ids,
            destinations,
            summary,
            created_work_item_id,
        }))
    }
}
