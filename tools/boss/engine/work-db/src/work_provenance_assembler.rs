//! Batched provenance assembler for [`boss_protocol::WorkProvenance`].
//!
//! Shared by single-item reads, creation responses, full board snapshots, and
//! incremental runtime patches so every surface reports the same provenance.
//! All database reads are batched via `json_each` over the requested slice —
//! never per-card connections or unbounded history scans.

use std::collections::{HashMap, HashSet};

use boss_protocol::{
    CREATED_VIA_ATTENTION, CREATED_VIA_BG_COORDINATOR, CREATED_VIA_BG_COORDINATOR_BOSS_BUG,
    CREATED_VIA_BG_FOLLOWUP_CARD_PREFIX, CREATED_VIA_BG_FOLLOWUP_PROPOSAL_PREFIX, CREATED_VIA_BOSSCTL,
    CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_CLI, CREATED_VIA_CONFLICT_RECOVERY_PREFIX,
    CREATED_VIA_DEFERRED_SCOPE_PREFIX, CREATED_VIA_DOC_COMMENT_PREFIX, CREATED_VIA_ENGINE_AUTO,
    CREATED_VIA_EXTERNAL_TRACKER_SYNC, CREATED_VIA_FLAG_CLEANUP_PREFIX, CREATED_VIA_GUIDE_COMMENT_PREFIX,
    CREATED_VIA_IDEA_GRADUATION_PREFIX, CREATED_VIA_MAC_APP, CREATED_VIA_MERGE_CONFLICT_PREFIX,
    CREATED_VIA_PLAN_RECOVERY, CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX, CREATED_VIA_PR_REVIEW_PREFIX,
    CREATED_VIA_PROGRESSION_PREFIX, CREATED_VIA_UNKNOWN, CreationTrigger, LAST_STATUS_ACTOR_BOSS, Task, TaskKind,
    WorkProvenance, WorkProvenanceAvailability, WorkProvenanceCreatorKind, WorkProvenancePart, WorkProvenanceSource,
    direct_creation_sentence, legacy_created_via_sentence, short_id_label,
};
use rusqlite::{Connection, params};

use crate::Result;
use crate::query_ensure::id_array;
use crate::schema_init::table_exists;
use crate::sql_table_mapper;

#[derive(Clone, bon::Builder)]
#[builder(on(String, into))]
struct StoredCreationRow {
    creator_actor: String,
    source_kind: Option<String>,
    source_work_item_id: Option<String>,
    source_execution_id: Option<String>,
    source_pr_url: Option<String>,
    source_pr_number: Option<i64>,
    gatekeeper_event_id: Option<String>,
    handled_work_item_id: Option<String>,
    coordinator_session_id: Option<String>,
    coordinator_generation_id: Option<String>,
    coordinator_message_id: Option<String>,
    coordinator_sent_at: Option<String>,
    coordinator_transport: Option<String>,
    reason: Option<String>,
}

#[derive(Clone, bon::Builder)]
#[builder(on(String, into))]
struct WorkItemRefRow {
    id: String,
    short_id: Option<i64>,
    product_id: String,
    product_slug: Option<String>,
    name: String,
    pr_url: Option<String>,
    deleted: bool,
}

#[derive(Clone)]
struct GatekeeperEventRow {
    event_id: String,
    trigger_kind: String,
    handled_work_item_id: String,
    decision_summary: Option<String>,
    action_kind: Option<String>,
}

#[derive(Clone, bon::Builder)]
#[builder(on(String, into))]
struct ReviewBatchRow {
    batch_id: Option<String>,
    proposal_id: Option<String>,
    execution_id: Option<String>,
    phase: Option<String>,
    pr_url: Option<String>,
    pr_number: Option<i64>,
    cycle_root_id: Option<String>,
    finding_count: Option<u32>,
}

#[derive(Clone)]
struct PrAttemptRow {
    work_item_id: String,
    pr_url: String,
    pr_number: i64,
}

#[derive(Clone)]
struct FollowupMatRow {
    attention_id: String,
    proposal_id: Option<String>,
    source_task_id: Option<String>,
    rationale: Option<String>,
}

#[derive(Clone)]
struct LegacyAuditRow {
    sequence: i64,
    actor: String,
    basis: String,
}

mod trigger;
mod trigger_refs;

#[derive(Default, bon::Builder)]
struct Prefetch {
    #[builder(default)]
    triggers: HashMap<String, CreationTrigger>,
    #[builder(default)]
    trigger_refs: trigger_refs::TriggerRefs,
    creation: HashMap<String, StoredCreationRow>,
    legacy_audit: HashMap<String, LegacyAuditRow>,
    automations: HashMap<String, String>,
    ideas: HashMap<String, String>,
    gk_by_event: HashMap<String, GatekeeperEventRow>,
    gk_by_target: HashMap<String, GatekeeperEventRow>,
    review_by_proposal: HashMap<String, ReviewBatchRow>,
    review_by_execution: HashMap<String, ReviewBatchRow>,
    review_by_revision: HashMap<String, ReviewBatchRow>,
    ci_remediations: HashMap<String, PrAttemptRow>,
    conflict_resolutions: HashMap<String, PrAttemptRow>,
    followups_by_task: HashMap<String, FollowupMatRow>,
    legacy_split_source: HashMap<String, String>,
    items_by_id: HashMap<String, WorkItemRefRow>,
    items_by_short: HashMap<(String, i64), WorkItemRefRow>,
}

pub(crate) fn attach_many(conn: &Connection, tasks: &mut [Task], chores: &mut [Task]) -> Result<()> {
    if tasks.is_empty() && chores.is_empty() {
        return Ok(());
    }

    let prefetch = load_prefetch(conn, tasks, chores)?;
    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        let mut provenance = assemble_one(task, &prefetch);
        if let Some(recorded) = prefetch.triggers.get(&task.id) {
            trigger::apply(&mut provenance, recorded, &prefetch);
        }
        task.provenance = Some(Box::new(provenance));
    }
    Ok(())
}

fn load_prefetch(conn: &Connection, tasks: &[Task], chores: &[Task]) -> Result<Prefetch> {
    let mut pf = Prefetch::default();
    let all_ids: Vec<&str> = tasks.iter().chain(chores.iter()).map(|t| t.id.as_str()).collect();
    let ids_json = id_array(&all_ids);

    // 1. Creation-time provenance rows (1 indexed query).
    if table_exists(conn, "work_item_creation_provenance")? {
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {STORED_CREATION_COLUMNS}, work_item_id
             FROM work_item_creation_provenance
             WHERE work_item_id IN (SELECT value FROM json_each(?1))"
        ))?;
        let rows = stmt.query_map([&ids_json], |row| {
            Ok((row.get::<_, String>(14)?, map_stored_creation_row(row)?))
        })?;
        for row in rows {
            let (id, rec) = row?;
            pf.creation.insert(id, rec);
        }
    }

    // Only insertion audit rows prove creation attribution; migration baselines
    // reflect mutable state observed later and cannot identify the creator.
    let legacy_ids: Vec<&str> = all_ids
        .iter()
        .copied()
        .filter(|id| !pf.creation.contains_key(*id))
        .collect();
    if !legacy_ids.is_empty() && table_exists(conn, "task_status_audit")? {
        let mut stmt = conn.prepare_cached(
            "SELECT work_item_id, actor, basis, id FROM task_status_audit
             WHERE work_item_id IN (SELECT value FROM json_each(?1))
               AND property = 'status' AND old_value IS NULL
               AND age_is_lower_bound = 0 AND basis != 'unknown_legacy'",
        )?;
        for row in stmt.query_map([id_array(&legacy_ids)], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })? {
            let (id, actor, basis, sequence) = row?;
            pf.legacy_audit
                .entry(id)
                .and_modify(|first| {
                    if sequence < first.sequence {
                        first.sequence = sequence;
                        first.actor.clone_from(&actor);
                        first.basis.clone_from(&basis);
                    }
                })
                .or_insert(LegacyAuditRow { sequence, actor, basis });
        }
    }

    // 2. Collect secondary IDs needed for this batch.
    let mut automation_ids = HashSet::new();
    let mut idea_ids = HashSet::new();
    let mut gk_event_ids = HashSet::new();
    let mut gk_target_ids = HashSet::new();
    let mut review_proposal_ids = HashSet::new();
    let mut review_exec_ids = HashSet::new();
    let mut review_rev_ids = HashSet::new();
    let mut ci_ids = HashSet::new();
    let mut conflict_ids = HashSet::new();
    let mut followup_task_ids = HashSet::new();
    let mut legacy_split_candidates = HashSet::new();
    let mut ref_item_ids: HashSet<String> = HashSet::new();
    let mut ref_short_ids: HashSet<(String, i64)> = HashSet::new();

    for task in tasks.iter().chain(chores.iter()) {
        if let Some(auto_id) = task.source_automation_id.as_deref() {
            automation_ids.insert(auto_id.to_owned());
        }
        if let Some(parent_id) = task.parent_task_id.as_deref() {
            ref_item_ids.insert(parent_id.to_owned());
        }
        if let Some(short_id) = task.origin_task_short_id {
            ref_short_ids.insert((task.product_id.clone(), short_id));
        }
        if let Some(rec) = pf.creation.get(&task.id) {
            if let Some(id) = rec.source_work_item_id.as_deref() {
                ref_item_ids.insert(id.to_owned());
            }
            if let Some(id) = rec.handled_work_item_id.as_deref() {
                ref_item_ids.insert(id.to_owned());
            }
            if let Some(event_id) = rec.gatekeeper_event_id.as_deref() {
                gk_event_ids.insert(event_id.to_owned());
            }
        }
        let via = task.created_via.as_str();
        if let Some((source_id, _, _)) = crate::merge::merge_intent_decision::parse_decision_provenance(via) {
            ref_item_ids.insert(source_id.to_owned());
        } else if let Some(idea_id) = via.strip_prefix(CREATED_VIA_IDEA_GRADUATION_PREFIX) {
            if !idea_id.is_empty() {
                idea_ids.insert(idea_id.to_owned());
            }
        } else if via == CREATED_VIA_BG_COORDINATOR_BOSS_BUG || via == CREATED_VIA_BG_COORDINATOR {
            if pf
                .creation
                .get(&task.id)
                .and_then(|r| r.gatekeeper_event_id.as_deref())
                .is_none()
            {
                gk_target_ids.insert(task.id.clone());
            }
        } else if via.starts_with(CREATED_VIA_PR_REVIEW_PREFIX) {
            let (key, root, scope, post_merge) = review_stamp(via);
            if let Some(root) = root {
                ref_item_ids.insert(root.to_owned());
            }
            if let Some(key) = key {
                review_proposal_ids.insert(key.to_owned());
                if !scope && !post_merge {
                    review_exec_ids.insert(key.to_owned());
                }
            }
            review_rev_ids.insert(task.id.clone());
        } else if let Some(ci_id) = via.strip_prefix(CREATED_VIA_CI_FIX_PREFIX) {
            if !ci_id.is_empty() {
                ci_ids.insert(ci_id.to_owned());
            }
        } else if let Some(cr_id) = via.strip_prefix(CREATED_VIA_MERGE_CONFLICT_PREFIX) {
            if !cr_id.is_empty() {
                conflict_ids.insert(cr_id.to_owned());
            }
        } else if let Some(orig_id) = via.strip_prefix(CREATED_VIA_CONFLICT_RECOVERY_PREFIX) {
            if !orig_id.is_empty() {
                ref_item_ids.insert(orig_id.to_owned());
            }
        } else if let Some(rest) = via.strip_prefix(CREATED_VIA_DEFERRED_SCOPE_PREFIX) {
            let mut segs = rest.split(':');
            if let Some(root_id) = segs.next().filter(|s| !s.is_empty()) {
                ref_item_ids.insert(root_id.to_owned());
            }
            if let Some(source_id) = segs.next().filter(|s| !s.is_empty()) {
                ref_item_ids.insert(source_id.to_owned());
            }
        } else if via == CREATED_VIA_ATTENTION
            || via.starts_with(CREATED_VIA_BG_FOLLOWUP_PROPOSAL_PREFIX)
            || via.starts_with(CREATED_VIA_BG_FOLLOWUP_CARD_PREFIX)
        {
            followup_task_ids.insert(task.id.clone());
        } else if via == CREATED_VIA_ENGINE_AUTO
            && pf
                .creation
                .get(&task.id)
                .and_then(|r| r.source_kind.as_deref())
                .is_none()
        {
            legacy_split_candidates.insert(task.id.clone());
        }
    }

    pf.triggers = crate::creation_triggers::load(conn, &ids_json)?;
    pf.trigger_refs = trigger_refs::load(
        conn,
        pf.triggers.values(),
        &mut ref_item_ids,
        &mut automation_ids,
        &mut idea_ids,
        &mut gk_event_ids,
    )?;

    // 3. Batch-load optional source tables only when IDs are present.
    load_automations(conn, &automation_ids, &mut pf.automations)?;
    load_ideas(conn, &idea_ids, &mut pf.ideas)?;
    load_gatekeeper(
        conn,
        &gk_event_ids,
        &gk_target_ids,
        &mut pf.gk_by_event,
        &mut pf.gk_by_target,
        &mut ref_item_ids,
    )?;
    load_reviews(
        conn,
        &review_proposal_ids,
        &review_exec_ids,
        &review_rev_ids,
        &mut pf,
        &mut ref_item_ids,
    )?;
    load_ci_and_conflicts(conn, &ci_ids, &conflict_ids, &mut pf, &mut ref_item_ids)?;
    load_followups(conn, &followup_task_ids, &mut pf.followups_by_task, &mut ref_item_ids)?;
    load_legacy_splits(
        conn,
        &legacy_split_candidates,
        &mut pf.legacy_split_source,
        &mut ref_item_ids,
    )?;

    // 4. Batch-load all referenced work items by canonical ID and (product_id, short_id).
    load_referenced_work_items(conn, &ref_item_ids, &ref_short_ids, &mut pf)?;

    Ok(pf)
}

fn load_automations(conn: &Connection, ids: &HashSet<String>, out: &mut HashMap<String, String>) -> Result<()> {
    if ids.is_empty() || !table_exists(conn, "automations")? {
        return Ok(());
    }
    let vec: Vec<&str> = ids.iter().map(String::as_str).collect();
    let mut stmt =
        conn.prepare_cached("SELECT id, name FROM automations WHERE id IN (SELECT value FROM json_each(?1))")?;
    for row in stmt.query_map([id_array(&vec)], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let (id, name) = row?;
        out.insert(id, name);
    }
    Ok(())
}

fn load_ideas(conn: &Connection, ids: &HashSet<String>, out: &mut HashMap<String, String>) -> Result<()> {
    if ids.is_empty() || !table_exists(conn, "ideas")? {
        return Ok(());
    }
    let vec: Vec<&str> = ids.iter().map(String::as_str).collect();
    let mut stmt = conn.prepare_cached("SELECT id, name FROM ideas WHERE id IN (SELECT value FROM json_each(?1))")?;
    for row in stmt.query_map([id_array(&vec)], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let (id, name) = row?;
        out.insert(id, name);
    }
    Ok(())
}

fn load_gatekeeper(
    conn: &Connection,
    event_ids: &HashSet<String>,
    target_ids: &HashSet<String>,
    by_event: &mut HashMap<String, GatekeeperEventRow>,
    by_target: &mut HashMap<String, GatekeeperEventRow>,
    ref_item_ids: &mut HashSet<String>,
) -> Result<()> {
    if !table_exists(conn, "gatekeeper_events")? {
        return Ok(());
    }
    if !event_ids.is_empty() {
        let vec: Vec<&str> = event_ids.iter().map(String::as_str).collect();
        let mut stmt = conn.prepare_cached(
            "SELECT id, trigger_kind, work_item_id, decision_summary
             FROM gatekeeper_events
             WHERE id IN (SELECT value FROM json_each(?1))",
        )?;
        for row in stmt.query_map([id_array(&vec)], |r| {
            Ok(GatekeeperEventRow {
                event_id: r.get(0)?,
                trigger_kind: r.get(1)?,
                handled_work_item_id: r.get(2)?,
                decision_summary: r.get(3)?,
                action_kind: None,
            })
        })? {
            let rec = row?;
            ref_item_ids.insert(rec.handled_work_item_id.clone());
            by_event.insert(rec.event_id.clone(), rec);
        }
    }
    if !target_ids.is_empty() && table_exists(conn, "gatekeeper_actions")? {
        let vec: Vec<&str> = target_ids.iter().map(String::as_str).collect();
        let mut stmt = conn.prepare_cached(
            "SELECT a.target_id, e.id, e.trigger_kind, e.work_item_id, e.decision_summary, a.action_kind
             FROM gatekeeper_actions a
             JOIN gatekeeper_events e ON e.id = a.gatekeeper_event_id
             WHERE a.target_id IN (SELECT value FROM json_each(?1))
               AND a.action_kind IN ('file_boss_bug', 'create_followup', 'create_prerequisite', 'create_revision')
             ORDER BY a.rowid DESC",
        )?;
        for row in stmt.query_map([id_array(&vec)], |r| {
            Ok((
                r.get::<_, String>(0)?,
                GatekeeperEventRow {
                    event_id: r.get(1)?,
                    trigger_kind: r.get(2)?,
                    handled_work_item_id: r.get(3)?,
                    decision_summary: r.get(4)?,
                    action_kind: r.get(5)?,
                },
            ))
        })? {
            let (target_id, rec) = row?;
            ref_item_ids.insert(rec.handled_work_item_id.clone());
            by_target.entry(target_id).or_insert(rec);
        }
    }
    Ok(())
}

fn load_reviews(
    conn: &Connection,
    proposal_ids: &HashSet<String>,
    exec_ids: &HashSet<String>,
    rev_ids: &HashSet<String>,
    pf: &mut Prefetch,
    ref_item_ids: &mut HashSet<String>,
) -> Result<()> {
    if !proposal_ids.is_empty() && table_exists(conn, "pr_review_batches")? {
        let vec: Vec<&str> = proposal_ids.iter().map(String::as_str).collect();
        let mut stmt = conn.prepare_cached(
            "SELECT b.final_verdict_proposal_id, b.id, b.phase, b.pr_url, b.pr_number, b.cycle_root_id,
                    (SELECT v.findings_count FROM pr_review_verdicts v
                     WHERE v.proposal_id = b.final_verdict_proposal_id OR v.batch_id = b.id
                     ORDER BY v.rowid DESC LIMIT 1) AS findings_count
             FROM pr_review_batches b
             WHERE b.final_verdict_proposal_id IN (SELECT value FROM json_each(?1))",
        )?;
        for row in stmt.query_map([id_array(&vec)], |r| {
            Ok((
                r.get::<_, String>(0)?,
                ReviewBatchRow {
                    batch_id: Some(r.get(1)?),
                    proposal_id: Some(r.get(0)?),
                    execution_id: None,
                    phase: Some(r.get(2)?),
                    pr_url: Some(r.get(3)?),
                    pr_number: Some(r.get(4)?),
                    cycle_root_id: Some(r.get(5)?),
                    finding_count: r.get::<_, Option<i64>>(6)?.and_then(|c| u32::try_from(c).ok()),
                },
            ))
        })? {
            let (prop_id, rec) = row?;
            if let Some(root) = rec.cycle_root_id.as_ref() {
                ref_item_ids.insert(root.clone());
            }
            pf.review_by_proposal.insert(prop_id, rec);
        }
    }
    if (!exec_ids.is_empty() || !rev_ids.is_empty()) && table_exists(conn, "pr_review_verdicts")? {
        if !exec_ids.is_empty() {
            let vec: Vec<&str> = exec_ids.iter().map(String::as_str).collect();
            let mut stmt = conn.prepare_cached(
                "SELECT v.execution_id, v.batch_id, v.proposal_id, v.work_item_id, v.findings_count,
                        b.phase, b.pr_url, b.pr_number
                 FROM pr_review_verdicts v
                 LEFT JOIN pr_review_batches b ON b.id = v.batch_id
                 WHERE v.execution_id IN (SELECT value FROM json_each(?1))
                 ORDER BY v.rowid DESC",
            )?;
            for row in stmt.query_map([id_array(&vec)], |r| {
                let exec_id: String = r.get(0)?;
                Ok((
                    exec_id.clone(),
                    ReviewBatchRow {
                        batch_id: r.get(1)?,
                        proposal_id: r.get(2)?,
                        execution_id: Some(exec_id),
                        phase: r.get(5)?,
                        pr_url: r.get(6)?,
                        pr_number: r.get(7)?,
                        cycle_root_id: Some(r.get(3)?),
                        finding_count: r.get::<_, Option<i64>>(4)?.and_then(|c| u32::try_from(c).ok()),
                    },
                ))
            })? {
                let (exec_id, rec) = row?;
                if let Some(root) = rec.cycle_root_id.as_ref() {
                    ref_item_ids.insert(root.clone());
                }
                pf.review_by_execution.entry(exec_id).or_insert(rec);
            }
        }
        if !rev_ids.is_empty() {
            let vec: Vec<&str> = rev_ids.iter().map(String::as_str).collect();
            let mut stmt = conn.prepare_cached(
                "SELECT v.revision_task_id, v.batch_id, v.proposal_id, v.execution_id,
                        v.work_item_id, v.findings_count, b.phase, b.pr_url, b.pr_number
                 FROM pr_review_verdicts v
                 LEFT JOIN pr_review_batches b ON b.id = v.batch_id
                 WHERE v.revision_task_id IN (SELECT value FROM json_each(?1))
                 ORDER BY v.rowid DESC",
            )?;
            for row in stmt.query_map([id_array(&vec)], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    ReviewBatchRow {
                        batch_id: r.get(1)?,
                        proposal_id: r.get(2)?,
                        execution_id: r.get(3)?,
                        phase: r.get(6)?,
                        pr_url: r.get(7)?,
                        pr_number: r.get(8)?,
                        cycle_root_id: Some(r.get(4)?),
                        finding_count: r.get::<_, Option<i64>>(5)?.and_then(|c| u32::try_from(c).ok()),
                    },
                ))
            })? {
                let (rev_id, rec) = row?;
                if let Some(root) = rec.cycle_root_id.as_ref() {
                    ref_item_ids.insert(root.clone());
                }
                pf.review_by_revision.entry(rev_id).or_insert(rec);
            }
        }
        if !rev_ids.is_empty() && table_exists(conn, "pr_review_finding_routes")? {
            let vec: Vec<&str> = rev_ids.iter().map(String::as_str).collect();
            let mut stmt = conn.prepare_cached(
                "SELECT r.destination_task_id, v.batch_id, v.proposal_id, v.execution_id,
                        v.work_item_id, v.findings_count, b.phase, b.pr_url, b.pr_number
                 FROM pr_review_finding_routes r
                 JOIN pr_review_verdicts v ON v.id = r.verdict_id
                 LEFT JOIN pr_review_batches b ON b.id = v.batch_id
                 WHERE r.destination_task_id IN (SELECT value FROM json_each(?1))
                 ORDER BY v.rowid DESC",
            )?;
            for row in stmt.query_map([id_array(&vec)], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    ReviewBatchRow {
                        batch_id: r.get(1)?,
                        proposal_id: r.get(2)?,
                        execution_id: r.get(3)?,
                        phase: r.get(6)?,
                        pr_url: r.get(7)?,
                        pr_number: r.get(8)?,
                        cycle_root_id: Some(r.get(4)?),
                        finding_count: r.get::<_, Option<i64>>(5)?.and_then(|c| u32::try_from(c).ok()),
                    },
                ))
            })? {
                let (dest_id, rec) = row?;
                if let Some(root) = rec.cycle_root_id.as_ref() {
                    ref_item_ids.insert(root.clone());
                }
                pf.review_by_revision.entry(dest_id).or_insert(rec);
            }
        }
    }
    Ok(())
}

fn load_ci_and_conflicts(
    conn: &Connection,
    ci_ids: &HashSet<String>,
    conflict_ids: &HashSet<String>,
    pf: &mut Prefetch,
    ref_item_ids: &mut HashSet<String>,
) -> Result<()> {
    if !ci_ids.is_empty() && table_exists(conn, "ci_remediations")? {
        let vec: Vec<&str> = ci_ids.iter().map(String::as_str).collect();
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {PR_ATTEMPT_COLUMNS}, id
             FROM ci_remediations
             WHERE id IN (SELECT value FROM json_each(?1))"
        ))?;
        for row in stmt.query_map([id_array(&vec)], |r| {
            Ok((r.get::<_, String>(3)?, map_pr_attempt_row(r)?))
        })? {
            let (id, rec) = row?;
            ref_item_ids.insert(rec.work_item_id.clone());
            pf.ci_remediations.insert(id, rec);
        }
    }
    if !conflict_ids.is_empty() && table_exists(conn, "conflict_resolutions")? {
        let vec: Vec<&str> = conflict_ids.iter().map(String::as_str).collect();
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {PR_ATTEMPT_COLUMNS}, id
             FROM conflict_resolutions
             WHERE id IN (SELECT value FROM json_each(?1))"
        ))?;
        for row in stmt.query_map([id_array(&vec)], |r| {
            Ok((r.get::<_, String>(3)?, map_pr_attempt_row(r)?))
        })? {
            let (id, rec) = row?;
            ref_item_ids.insert(rec.work_item_id.clone());
            pf.conflict_resolutions.insert(id, rec);
        }
    }
    Ok(())
}

fn load_followups(
    conn: &Connection,
    task_ids: &HashSet<String>,
    out: &mut HashMap<String, FollowupMatRow>,
    ref_item_ids: &mut HashSet<String>,
) -> Result<()> {
    if task_ids.is_empty() || !table_exists(conn, "followup_materializations")? {
        return Ok(());
    }
    let vec: Vec<&str> = task_ids.iter().map(String::as_str).collect();
    let mut stmt = conn.prepare_cached(
        "SELECT fm.task_id, fm.attention_id, a.source_proposal_id, g.source_task_id, a.rationale
         FROM followup_materializations fm
         JOIN attentions a ON a.id = fm.attention_id
         JOIN attention_groups g ON g.id = a.group_id
         WHERE fm.task_id IN (SELECT value FROM json_each(?1))",
    )?;
    for row in stmt.query_map([id_array(&vec)], |r| {
        Ok((
            r.get::<_, String>(0)?,
            FollowupMatRow {
                attention_id: r.get(1)?,
                proposal_id: r.get(2)?,
                source_task_id: r.get(3)?,
                rationale: r.get(4)?,
            },
        ))
    })? {
        let (task_id, rec) = row?;
        if let Some(src) = rec.source_task_id.as_ref() {
            ref_item_ids.insert(src.clone());
        }
        out.insert(task_id, rec);
    }
    Ok(())
}

fn load_legacy_splits(
    conn: &Connection,
    candidates: &HashSet<String>,
    out: &mut HashMap<String, String>,
    ref_item_ids: &mut HashSet<String>,
) -> Result<()> {
    if candidates.is_empty()
        || !table_exists(conn, "task_status_audit")?
        || !table_exists(conn, "work_item_dependencies")?
    {
        return Ok(());
    }
    let vec: Vec<&str> = candidates.iter().map(String::as_str).collect();
    let mut stmt = conn.prepare_cached(
        "SELECT DISTINCT a.work_item_id, d.dependent_id
         FROM task_status_audit a
         JOIN work_item_dependencies d ON d.prerequisite_id = a.work_item_id
         WHERE a.work_item_id IN (SELECT value FROM json_each(?1))
           AND a.property = 'status' AND a.old_value IS NULL
           AND a.basis LIKE '%over_limit_split%'",
    )?;
    for row in stmt.query_map([id_array(&vec)], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let (task_id, dependent_id) = row?;
        ref_item_ids.insert(dependent_id.clone());
        out.entry(task_id).or_insert(dependent_id);
    }
    Ok(())
}

fn load_referenced_work_items(
    conn: &Connection,
    ref_item_ids: &HashSet<String>,
    ref_short_ids: &HashSet<(String, i64)>,
    pf: &mut Prefetch,
) -> Result<()> {
    if !ref_item_ids.is_empty() {
        let vec: Vec<&str> = ref_item_ids.iter().map(String::as_str).collect();
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {WORK_ITEM_REF_COLUMNS} FROM (
                 SELECT t.id, t.short_id, t.product_id, p.slug AS product_slug, t.name, t.pr_url,
                        (t.deleted_at IS NOT NULL) AS deleted
                 FROM tasks t
                 LEFT JOIN products p ON p.id = t.product_id
                 WHERE t.id IN (SELECT value FROM json_each(?1))
             )"
        ))?;
        for row in stmt.query_map([id_array(&vec)], map_ref_row)? {
            let item = row?;
            if let Some(short) = item.short_id {
                pf.items_by_short.insert((item.product_id.clone(), short), item.clone());
            }
            pf.items_by_id.insert(item.id.clone(), item);
        }
    }
    if !ref_short_ids.is_empty() {
        let mut by_product: HashMap<&str, Vec<i64>> = HashMap::new();
        for (prod, short) in ref_short_ids {
            if !pf.items_by_short.contains_key(&(prod.clone(), *short)) {
                by_product.entry(prod.as_str()).or_default().push(*short);
            }
        }
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {WORK_ITEM_REF_COLUMNS} FROM (
                 SELECT t.id, t.short_id, t.product_id, p.slug AS product_slug, t.name, t.pr_url,
                        (t.deleted_at IS NOT NULL) AS deleted
                 FROM tasks t
                 LEFT JOIN products p ON p.id = t.product_id
                 WHERE t.product_id = ?1
                   AND t.short_id IN (SELECT value FROM json_each(?2))
             )"
        ))?;
        for (product_id, shorts) in by_product {
            let shorts_json = serde_json::to_string(&shorts)?;
            for row in stmt.query_map(params![product_id, shorts_json], map_ref_row)? {
                let item = row?;
                if let Some(short) = item.short_id {
                    pf.items_by_short.insert((item.product_id.clone(), short), item.clone());
                }
                pf.items_by_id.insert(item.id.clone(), item);
            }
        }
    }
    Ok(())
}

sql_table_mapper! {
    const STORED_CREATION_COLUMNS columns;
    fn map_stored_creation_row -> StoredCreationRow {
        creator_actor, source_kind, source_work_item_id, source_execution_id, source_pr_url, source_pr_number,
        gatekeeper_event_id, handled_work_item_id, coordinator_session_id, coordinator_generation_id,
        coordinator_message_id, coordinator_sent_at, coordinator_transport, reason,
    }
}

sql_table_mapper! {
    const PR_ATTEMPT_COLUMNS columns;
    fn map_pr_attempt_row -> PrAttemptRow {
        work_item_id, pr_url, pr_number,
    }
}

sql_table_mapper! {
    const WORK_ITEM_REF_COLUMNS columns;
    fn map_ref_row -> WorkItemRefRow {
        id, short_id, product_id, product_slug, name, pr_url: nonempty, deleted: flag,
    }
}

fn work_item_source(id: &str, pf: &Prefetch) -> (WorkProvenanceSource, String) {
    match pf.items_by_id.get(id) {
        Some(item) => {
            let label = short_id_label(item.short_id).unwrap_or_else(|| item.name.clone());
            (
                WorkProvenanceSource::WorkItem {
                    id: item.id.clone(),
                    short_id: item.short_id,
                    product_id: Some(item.product_id.clone()),
                    product_slug: item.product_slug.clone(),
                    name: Some(item.name.clone()),
                    unavailable: item.deleted,
                },
                label,
            )
        }
        None => (
            WorkProvenanceSource::WorkItem {
                id: id.to_owned(),
                short_id: None,
                product_id: None,
                product_slug: None,
                name: None,
                unavailable: true,
            },
            "unavailable item".to_owned(),
        ),
    }
}

fn review_stamp(via: &str) -> (Option<&str>, Option<&str>, bool, bool) {
    use crate::review_scope_gate::{CREATED_VIA_ACCEPTED_PREFIX, CREATED_VIA_FOLLOWUP_PREFIX, CREATED_VIA_PREFIX};
    // Non-blocking routing keys are resolved through
    // `pr_review_finding_routes`; their suffix is not a proposal/execution id.
    if via.starts_with(crate::review::non_blocking_finding_routing::NON_BLOCKING_CREATED_VIA_PREFIX) {
        return (None, None, false, false);
    }
    if let Some(rest) = via.strip_prefix(CREATED_VIA_PREFIX) {
        let (root, proposal) = rest.rsplit_once(':').unwrap_or(("", rest));
        return (Some(proposal), (!root.is_empty()).then_some(root), true, false);
    }
    if let Some(proposal) = via
        .strip_prefix(CREATED_VIA_ACCEPTED_PREFIX)
        .or_else(|| via.strip_prefix(CREATED_VIA_FOLLOWUP_PREFIX))
    {
        return (Some(proposal), None, true, false);
    }
    if let Some(proposal) = via.strip_prefix(CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX) {
        return (Some(proposal), None, false, true);
    }
    (
        via.strip_prefix(crate::review_findings_followup::CREATED_VIA_OUT_OF_DIFF_PREFIX)
            .or_else(|| via.strip_prefix(CREATED_VIA_PR_REVIEW_PREFIX))
            .filter(|s| !s.is_empty()),
        None,
        false,
        false,
    )
}

fn pr_source(url: Option<String>, number: Option<i64>) -> Option<(WorkProvenanceSource, String)> {
    let url = url.filter(|u| !u.trim().is_empty());
    let number = number.or_else(|| {
        url.as_deref()
            .and_then(boss_github::pr_url::pr_number_from_url)
            .and_then(|n| i64::try_from(n).ok())
    });
    if url.is_none() && number.is_none() {
        return None;
    }
    let repo = url
        .as_deref()
        .and_then(boss_github::pr_url::repo_from_pr_url_lenient)
        .map(str::to_owned);
    let label = match number {
        Some(n) => format!("PR #{n}"),
        None => "pull request".to_owned(),
    };
    Some((WorkProvenanceSource::PullRequest { url, number, repo }, label))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LegacyPeer<'a> {
    Worker { execution_id: &'a str },
    SocketClient,
    MacApp,
    Unknown,
}

fn parse_legacy_peer(basis: &str) -> LegacyPeer<'_> {
    let mut peer_token = None;
    let mut pid_unknown = false;
    for token in basis.split_whitespace() {
        if let Some(peer) = token.strip_prefix("peer=") {
            peer_token = Some(peer);
        } else if token == "pid=unknown" {
            pid_unknown = true;
        }
    }
    match peer_token {
        Some(peer) => {
            if let Some(run_id) = peer
                .strip_prefix("worker:")
                .or_else(|| peer.strip_prefix("progression:"))
                .filter(|id| !id.is_empty())
            {
                LegacyPeer::Worker { execution_id: run_id }
            } else if peer == "mac_app" {
                LegacyPeer::MacApp
            } else if peer == "socket_client" && !pid_unknown {
                LegacyPeer::SocketClient
            } else {
                LegacyPeer::Unknown
            }
        }
        None => LegacyPeer::Unknown,
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct AssemblyContext<'a> {
    task: &'a Task,
    pf: &'a Prefetch,
    created: Option<&'a StoredCreationRow>,
    legacy: Option<&'a LegacyAuditRow>,
    creator_actor: Option<String>,
    reason: Option<String>,
    availability: WorkProvenanceAvailability,
}

impl<'a> AssemblyContext<'a> {
    fn new(task: &'a Task, pf: &'a Prefetch) -> Self {
        let created = pf.creation.get(&task.id);
        let legacy = pf.legacy_audit.get(&task.id);
        let creator_actor = created
            .map(|r| r.creator_actor.clone())
            .or_else(|| legacy.map(|r| r.actor.clone()));
        let reason = created.and_then(|r| r.reason.clone());
        let availability = if created.is_none() && legacy.is_some() {
            WorkProvenanceAvailability::Recovered
        } else {
            WorkProvenanceAvailability::Recorded
        };
        Self {
            task,
            pf,
            created,
            legacy,
            creator_actor,
            reason,
            availability,
        }
    }

    fn via(&self) -> &str {
        self.task.created_via.as_str()
    }

    fn legacy_peer(&self) -> Option<LegacyPeer<'a>> {
        if self.created.is_some() {
            return None;
        }
        self.legacy.map(|row| parse_legacy_peer(&row.basis))
    }

    fn draft(&self, creator_kind: WorkProvenanceCreatorKind, creator_label: &'static str) -> ProvenanceDraft {
        ProvenanceDraft {
            creator_kind,
            creator_label,
            summary: String::new(),
            availability: self.availability,
            parts: Vec::new(),
            sources: Vec::new(),
            creator_actor: self.creator_actor.clone(),
            reason: self.reason.clone(),
        }
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct ProvenanceDraft {
    creator_kind: WorkProvenanceCreatorKind,
    creator_label: &'static str,
    summary: String,
    availability: WorkProvenanceAvailability,
    parts: Vec<WorkProvenancePart>,
    sources: Vec<WorkProvenanceSource>,
    creator_actor: Option<String>,
    reason: Option<String>,
}

impl ProvenanceDraft {
    fn push_text(&mut self, text: &str) {
        if !text.is_empty() {
            self.parts.push(WorkProvenancePart::Text { text: text.to_owned() });
        }
    }

    fn push_source(&mut self, src: WorkProvenanceSource, label: String) {
        let idx = self.sources.len();
        self.sources.push(src);
        self.parts.push(WorkProvenancePart::Source {
            source_index: idx,
            label,
        });
    }

    fn default_actor(mut self, actor: &str) -> Self {
        if self.creator_actor.is_none() {
            self.creator_actor = Some(actor.to_owned());
        }
        self
    }

    fn finish(self, task: &Task) -> WorkProvenance {
        build_provenance(task, self)
    }
}

/// Assemble provenance for a single work item by trying origin families in
/// explicit precedence order:
/// 1. Gatekeeper / background coordinator
/// 2. PR review, CI fix, merge conflict, and PR/doc/guide comment revisions
/// 3. Splits, deferred scope, idea graduation, and attention follow-ups
/// 4. Automations and specialized engine stamps (decision, progression, flags, external sync)
/// 5. Interactive coordinator chat / terminal
/// 6. Worker / agent and human (macOS app, CLI, bossctl)
/// 7. Ordinary automatic engine work (`engine_auto`)
/// 8. Explicit legacy / unavailable fallback (never guessed)
fn assemble_one(task: &Task, pf: &Prefetch) -> WorkProvenance {
    let ctx = AssemblyContext::new(task, pf);
    try_assemble_gatekeeper(&ctx)
        .or_else(|| try_assemble_review_and_revision(&ctx))
        .or_else(|| try_assemble_split_and_followup(&ctx))
        .or_else(|| try_assemble_automation_and_engine(&ctx))
        .or_else(|| try_assemble_coordinator(&ctx))
        .or_else(|| try_assemble_human_and_cli(&ctx))
        .or_else(|| try_assemble_engine_auto(&ctx))
        .unwrap_or_else(|| assemble_legacy_unknown(&ctx))
}

fn try_assemble_gatekeeper(ctx: &AssemblyContext<'_>) -> Option<WorkProvenance> {
    let via = ctx.via();
    let task = ctx.task;
    let pf = ctx.pf;
    let created = ctx.created;

    let triggered_event_id = match pf.triggers.get(&task.id) {
        Some(CreationTrigger::GatekeeperAction { gatekeeper_event_id }) => Some(gatekeeper_event_id.as_str()),
        _ => None,
    };

    // Background coordinator bug filing & audited gatekeeper creations.
    if triggered_event_id.is_some() || via == CREATED_VIA_BG_COORDINATOR_BOSS_BUG || via == CREATED_VIA_BG_COORDINATOR {
        let mut draft = ctx.draft(
            WorkProvenanceCreatorKind::BackgroundCoordinator,
            "Background coordinator",
        );
        let is_bug = via == CREATED_VIA_BG_COORDINATOR_BOSS_BUG;
        let recorded_event_id = triggered_event_id.or_else(|| created.and_then(|r| r.gatekeeper_event_id.as_deref()));
        let recorded_handled_id = created.and_then(|r| r.handled_work_item_id.as_deref());
        let gk = recorded_event_id
            .and_then(|eid| pf.gk_by_event.get(eid))
            .or_else(|| pf.gk_by_target.get(&task.id));
        if recorded_event_id.is_none() && gk.is_some() {
            draft.availability = WorkProvenanceAvailability::Recovered;
        }
        let event_id = recorded_event_id
            .map(str::to_owned)
            .or_else(|| gk.map(|g| g.event_id.clone()));
        let handled_id = recorded_handled_id
            .map(str::to_owned)
            .or_else(|| gk.map(|g| g.handled_work_item_id.clone()));
        if draft.reason.is_none() {
            draft.reason = gk.and_then(|g| g.decision_summary.clone());
        }
        let verb = if is_bug {
            "Background coordinator filed a Boss bug"
        } else if task.kind == TaskKind::Revision
            || gk.and_then(|g| g.action_kind.as_deref()) == Some("create_revision")
        {
            "Background coordinator created a revision"
        } else {
            "Background coordinator created a task"
        };
        draft.summary = if let Some(eid) = event_id {
            let handled_row = handled_id.as_deref().and_then(|hid| pf.items_by_id.get(hid));
            let handled_unavailable = handled_id.is_some() && handled_row.is_none_or(|r| r.deleted);
            let label = handled_row
                .and_then(|r| short_id_label(r.short_id).or_else(|| Some(r.name.clone())))
                .unwrap_or_else(|| format!("digest event {eid}"));
            draft.push_text(&format!("{verb} while handling "));
            draft.push_source(
                WorkProvenanceSource::DigestEvent {
                    event_id: eid,
                    trigger_kind: gk.map(|g| g.trigger_kind.clone()),
                    handled_work_item_id: handled_id,
                    handled_work_item_short_id: handled_row.and_then(|r| r.short_id),
                    handled_work_item_product_id: handled_row.map(|r| r.product_id.clone()),
                    handled_work_item_name: handled_row.map(|r| r.name.clone()),
                    handled_work_item_unavailable: handled_unavailable,
                },
                label.clone(),
            );
            format!("{verb} while handling {label}")
        } else {
            draft.availability = WorkProvenanceAvailability::Unavailable;
            draft.push_text(verb);
            verb.to_owned()
        };
        if let Some(parent_id) = task.parent_task_id.as_deref() {
            let (src, _) = work_item_source(parent_id, pf);
            draft.sources.push(src);
            if let Some((pr_src, _)) = pr_source(
                task.revision_parent_pr_url
                    .clone()
                    .or_else(|| pf.items_by_id.get(parent_id).and_then(|r| r.pr_url.clone())),
                task.origin_pr_number,
            ) {
                draft.sources.push(pr_src);
            }
        }
        return Some(draft.default_actor("bg_coordinator").finish(task));
    }

    // Background coordinator follow-up proposal / card.
    if via.starts_with(CREATED_VIA_BG_FOLLOWUP_PROPOSAL_PREFIX) || via.starts_with(CREATED_VIA_BG_FOLLOWUP_CARD_PREFIX)
    {
        let mut draft = ctx.draft(
            WorkProvenanceCreatorKind::BackgroundCoordinator,
            "Background coordinator",
        );
        let is_card = via.starts_with(CREATED_VIA_BG_FOLLOWUP_CARD_PREFIX);
        let proposal_key = via
            .strip_prefix(CREATED_VIA_BG_FOLLOWUP_PROPOSAL_PREFIX)
            .or_else(|| via.strip_prefix(CREATED_VIA_BG_FOLLOWUP_CARD_PREFIX))
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mat = pf.followups_by_task.get(&task.id);
        let origin_row = mat
            .and_then(|m| m.source_task_id.as_deref())
            .and_then(|id| pf.items_by_id.get(id))
            .or_else(|| {
                task.origin_task_short_id
                    .and_then(|s| pf.items_by_short.get(&(task.product_id.clone(), s)))
            });
        if draft.reason.is_none() {
            draft.reason = mat.and_then(|m| m.rationale.clone());
        }
        let origin_label = origin_row
            .and_then(|r| short_id_label(r.short_id).or_else(|| Some(r.name.clone())))
            .or_else(|| short_id_label(task.origin_task_short_id));
        let unavailable = origin_row.is_none_or(|r| r.deleted);
        let prefix_text = if is_card {
            "Background coordinator forwarded a follow-up"
        } else {
            "Background coordinator created a follow-up"
        };
        draft.summary = if let Some(label) = origin_label {
            draft.push_text(&format!("{prefix_text} from "));
            draft.push_source(
                WorkProvenanceSource::SplitFollowup {
                    relation: "followup".into(),
                    origin_work_item_id: origin_row.map(|r| r.id.clone()),
                    origin_short_id: origin_row.and_then(|r| r.short_id).or(task.origin_task_short_id),
                    origin_product_id: origin_row.map(|r| r.product_id.clone()),
                    origin_name: origin_row.map(|r| r.name.clone()),
                    proposal_id: mat.and_then(|m| m.proposal_id.clone()).or(proposal_key),
                    attention_id: mat.map(|m| m.attention_id.clone()),
                    idea_id: None,
                    unavailable,
                },
                label.clone(),
            );
            format!("{prefix_text} from {label}")
        } else {
            draft.sources.push(WorkProvenanceSource::SplitFollowup {
                relation: "followup".into(),
                origin_work_item_id: None,
                origin_short_id: task.origin_task_short_id,
                origin_product_id: None,
                origin_name: None,
                proposal_id: mat.and_then(|m| m.proposal_id.clone()).or(proposal_key),
                attention_id: mat.map(|m| m.attention_id.clone()),
                idea_id: None,
                unavailable: true,
            });
            draft.push_text(prefix_text);
            prefix_text.to_owned()
        };
        if let Some((pr_src, _)) = pr_source(origin_row.and_then(|r| r.pr_url.clone()), task.origin_pr_number) {
            draft.sources.push(pr_src);
        }
        return Some(draft.default_actor("bg_coordinator").finish(task));
    }

    None
}

fn try_assemble_review_and_revision(ctx: &AssemblyContext<'_>) -> Option<WorkProvenance> {
    let via = ctx.via();
    let task = ctx.task;
    let pf = ctx.pf;
    let created = ctx.created;

    // A PR comment is human feedback, independent of automated review batches.
    if let Some(stamp) = via.strip_prefix("pr-comment:") {
        let mut draft = ctx.draft(WorkProvenanceCreatorKind::HumanPrComment, "PR comment");
        draft.summary = "Human-requested revision from PR comment".to_owned();
        draft.push_text(&draft.summary.clone());
        if let Some((pr, comment_id)) = stamp.rsplit_once(':')
            && let Some((repo, number)) = pr.rsplit_once('#')
            && let Ok(number) = number.parse::<i64>()
        {
            let url = format!("https://github.com/{repo}/pull/{number}");
            if let Some((src, _)) = pr_source(Some(url.clone()), Some(number)) {
                draft.sources.push(src);
            }
            draft.sources.push(WorkProvenanceSource::PrComment {
                url: format!("{url}#issuecomment-{comment_id}"),
                comment_id: comment_id.to_owned(),
            });
        }
        return Some(draft.finish(task));
    }

    // PR review (post-merge, scope, pre-merge).
    if via.starts_with(CREATED_VIA_PR_REVIEW_PREFIX) {
        let mut draft = ctx.draft(WorkProvenanceCreatorKind::PrReview, "PR review");
        let (raw_key, scope_root, is_scope, is_post_merge) = review_stamp(via);
        let review = raw_key
            .and_then(|k| pf.review_by_proposal.get(k).or_else(|| pf.review_by_execution.get(k)))
            .or_else(|| pf.review_by_revision.get(&task.id));
        let phase = if is_post_merge {
            Some("post_merge".to_owned())
        } else {
            review
                .and_then(|r| r.phase.clone())
                .or_else(|| (!is_scope).then(|| "pre_merge".to_owned()))
        };
        let finding_count = review.and_then(|r| r.finding_count);
        let origin_row = scope_root
            .and_then(|id| pf.items_by_id.get(id))
            .or_else(|| task.parent_task_id.as_deref().and_then(|id| pf.items_by_id.get(id)))
            .or_else(|| {
                review
                    .and_then(|r| r.cycle_root_id.as_deref())
                    .and_then(|id| pf.items_by_id.get(id))
            })
            .or_else(|| {
                task.origin_task_short_id
                    .and_then(|s| pf.items_by_short.get(&(task.product_id.clone(), s)))
            });
        let pr_url = review
            .and_then(|r| r.pr_url.clone())
            .or_else(|| created.and_then(|r| r.source_pr_url.clone()))
            .or_else(|| task.revision_parent_pr_url.clone())
            .or_else(|| origin_row.and_then(|r| r.pr_url.clone()));
        let pr_number = review
            .and_then(|r| r.pr_number)
            .or_else(|| created.and_then(|r| r.source_pr_number))
            .or(task.origin_pr_number);

        let review_label = match phase.as_deref() {
            Some("post_merge") => "post-merge PR review",
            Some("scope") => "PR review scope decision",
            _ => "PR review",
        };
        let findings_suffix = match finding_count {
            Some(1) => " (1 finding)".to_owned(),
            Some(n) if n > 1 => format!(" ({n} findings)"),
            _ => String::new(),
        };

        draft.push_text("Created from ");
        draft.summary = if let Some((pr_src, pr_label)) = pr_source(pr_url, pr_number) {
            draft.push_source(pr_src, pr_label.clone());
            draft.push_text(&format!(" {review_label}{findings_suffix}"));
            format!("Created from {pr_label} {review_label}{findings_suffix}")
        } else {
            draft.push_text(&format!("{review_label}{findings_suffix}"));
            format!("Created from {review_label}{findings_suffix}")
        };

        draft.sources.push(WorkProvenanceSource::ReviewBatch {
            batch_id: review.and_then(|r| r.batch_id.clone()),
            proposal_id: review.and_then(|r| r.proposal_id.clone()).or_else(|| {
                (is_post_merge || is_scope)
                    .then(|| raw_key.map(str::to_owned))
                    .flatten()
            }),
            execution_id: review.and_then(|r| r.execution_id.clone()).or_else(|| {
                (!is_post_merge && !is_scope)
                    .then(|| raw_key.map(str::to_owned))
                    .flatten()
            }),
            phase,
            finding_count,
        });
        if let Some(item) = origin_row {
            draft.sources.push(WorkProvenanceSource::WorkItem {
                id: item.id.clone(),
                short_id: item.short_id,
                product_id: Some(item.product_id.clone()),
                product_slug: item.product_slug.clone(),
                name: Some(item.name.clone()),
                unavailable: item.deleted,
            });
        }
        return Some(draft.default_actor("engine").finish(task));
    }

    // CI fix.
    if let Some(ci_id) = via.strip_prefix(CREATED_VIA_CI_FIX_PREFIX) {
        let mut draft = ctx.draft(WorkProvenanceCreatorKind::CiFix, "CI fix");
        let attempt = pf.ci_remediations.get(ci_id);
        let parent_id = task
            .parent_task_id
            .as_deref()
            .or_else(|| attempt.map(|a| a.work_item_id.as_str()));
        let pr_url = attempt
            .map(|a| a.pr_url.clone())
            .or_else(|| task.revision_parent_pr_url.clone())
            .or_else(|| {
                parent_id
                    .and_then(|id| pf.items_by_id.get(id))
                    .and_then(|r| r.pr_url.clone())
            });
        let pr_number = attempt.map(|a| a.pr_number).or(task.origin_pr_number);
        draft.summary = if let Some((pr_src, pr_label)) = pr_source(pr_url, pr_number) {
            draft.push_text("Automatic CI fix for ");
            draft.push_source(pr_src, pr_label.clone());
            format!("Automatic CI fix for {pr_label}")
        } else {
            draft.push_text("Automatic CI fix");
            "Automatic CI fix".to_owned()
        };
        if let Some(pid) = parent_id {
            let (src, _) = work_item_source(pid, pf);
            draft.sources.push(src);
        }
        return Some(draft.default_actor("engine").finish(task));
    }

    // Merge conflict & conflict recovery.
    if via.starts_with(CREATED_VIA_MERGE_CONFLICT_PREFIX) || via.starts_with(CREATED_VIA_CONFLICT_RECOVERY_PREFIX) {
        let mut draft = ctx.draft(WorkProvenanceCreatorKind::MergeConflict, "Merge conflict");
        let attempt = via
            .strip_prefix(CREATED_VIA_MERGE_CONFLICT_PREFIX)
            .and_then(|id| pf.conflict_resolutions.get(id));
        let parent_id = task
            .parent_task_id
            .as_deref()
            .or_else(|| attempt.map(|a| a.work_item_id.as_str()))
            .or_else(|| via.strip_prefix(CREATED_VIA_CONFLICT_RECOVERY_PREFIX));
        let pr_url = attempt
            .map(|a| a.pr_url.clone())
            .or_else(|| task.revision_parent_pr_url.clone())
            .or_else(|| {
                parent_id
                    .and_then(|id| pf.items_by_id.get(id))
                    .and_then(|r| r.pr_url.clone())
            });
        let pr_number = attempt.map(|a| a.pr_number).or(task.origin_pr_number);
        let prefix = if via.starts_with(CREATED_VIA_CONFLICT_RECOVERY_PREFIX) {
            "Conflict-recovery revision for "
        } else {
            "Automatic merge-conflict resolution for "
        };
        draft.summary = if let Some((pr_src, pr_label)) = pr_source(pr_url, pr_number) {
            draft.push_text(prefix);
            draft.push_source(pr_src, pr_label.clone());
            format!("{prefix}{pr_label}")
        } else {
            let trimmed = prefix.trim_end_matches(" for ");
            draft.push_text(trimmed);
            trimmed.to_owned()
        };
        if let Some(pid) = parent_id {
            let (src, _) = work_item_source(pid, pf);
            draft.sources.push(src);
        }
        return Some(draft.default_actor("engine").finish(task));
    }

    // Doc / guide comments.
    if via.starts_with(CREATED_VIA_DOC_COMMENT_PREFIX) || via.starts_with(CREATED_VIA_GUIDE_COMMENT_PREFIX) {
        let is_guide = via.starts_with(CREATED_VIA_GUIDE_COMMENT_PREFIX);
        let mut draft = ctx.draft(
            WorkProvenanceCreatorKind::DocComment,
            if is_guide { "Review guide" } else { "Doc comment" },
        );
        let label = if is_guide {
            "Review-guide comment revision"
        } else {
            "Document-comment revision"
        };
        draft.push_text(label);
        if let Some(pid) = task.parent_task_id.as_deref() {
            let (src, item_label) = work_item_source(pid, pf);
            draft.push_text(" for ");
            draft.push_source(src, item_label);
            if let Some((pr_src, _)) = pr_source(
                task.revision_parent_pr_url
                    .clone()
                    .or_else(|| pf.items_by_id.get(pid).and_then(|r| r.pr_url.clone())),
                task.origin_pr_number,
            ) {
                draft.sources.push(pr_src);
            }
        }
        draft.summary = label.to_owned();
        return Some(draft.finish(task));
    }

    None
}

fn try_assemble_split_and_followup(ctx: &AssemblyContext<'_>) -> Option<WorkProvenance> {
    let via = ctx.via();
    let task = ctx.task;
    let pf = ctx.pf;
    let created = ctx.created;

    if via.starts_with("major-deferred-scope-continue:") {
        let mut draft = ctx.draft(WorkProvenanceCreatorKind::DeferredScope, "Deferred scope");
        draft.summary = revision_summary_with_parent(
            "Owner-requested revision to finish deferred scope",
            task,
            pf,
            &mut draft.sources,
            &mut draft.parts,
        );
        return Some(draft.finish(task));
    }

    // Deferred scope.
    if let Some(rest) = via.strip_prefix(CREATED_VIA_DEFERRED_SCOPE_PREFIX) {
        let mut draft = ctx.draft(WorkProvenanceCreatorKind::DeferredScope, "Deferred scope");
        let mut segs = rest.split(':');
        let root_id = segs.next().filter(|s| !s.is_empty());
        let source_id = segs.next().filter(|s| !s.is_empty()).or(root_id);
        let origin_row = source_id
            .and_then(|id| pf.items_by_id.get(id))
            .or_else(|| root_id.and_then(|id| pf.items_by_id.get(id)))
            .or_else(|| {
                task.origin_task_short_id
                    .and_then(|s| pf.items_by_short.get(&(task.product_id.clone(), s)))
            });
        let unavailable = origin_row.is_none_or(|r| r.deleted);
        let label = origin_row
            .and_then(|r| short_id_label(r.short_id).or_else(|| Some(r.name.clone())))
            .or_else(|| short_id_label(task.origin_task_short_id))
            .unwrap_or_else(|| "unavailable item".to_owned());
        if unavailable {
            draft.availability = WorkProvenanceAvailability::Unavailable;
        }
        draft.push_text("Deferred scope from ");
        draft.push_source(
            WorkProvenanceSource::SplitFollowup {
                relation: "deferred_scope".into(),
                origin_work_item_id: origin_row
                    .map(|r| r.id.clone())
                    .or_else(|| source_id.map(str::to_owned)),
                origin_short_id: origin_row.and_then(|r| r.short_id).or(task.origin_task_short_id),
                origin_product_id: origin_row.map(|r| r.product_id.clone()),
                origin_name: origin_row.map(|r| r.name.clone()),
                proposal_id: None,
                attention_id: None,
                idea_id: None,
                unavailable,
            },
            label.clone(),
        );
        if let Some((pr_src, _)) = pr_source(origin_row.and_then(|r| r.pr_url.clone()), task.origin_pr_number) {
            draft.sources.push(pr_src);
        }
        draft.summary = format!("Deferred scope from {label}");
        return Some(draft.default_actor("engine").finish(task));
    }

    // Idea graduation.
    if let Some(idea_id) = via.strip_prefix(CREATED_VIA_IDEA_GRADUATION_PREFIX) {
        let mut draft = ctx.draft(WorkProvenanceCreatorKind::IdeaGraduation, "Idea");
        let idea_name = pf.ideas.get(idea_id).cloned();
        let unavailable = idea_name.is_none();
        if unavailable {
            draft.availability = WorkProvenanceAvailability::Unavailable;
        }
        let label = idea_name.clone().unwrap_or_else(|| "deleted idea".to_owned());
        draft.push_text("Graduated from idea ");
        draft.push_source(
            WorkProvenanceSource::SplitFollowup {
                relation: "idea_graduation".into(),
                origin_work_item_id: None,
                origin_short_id: None,
                origin_product_id: None,
                origin_name: idea_name,
                proposal_id: None,
                attention_id: None,
                idea_id: Some(idea_id.to_owned()),
                unavailable,
            },
            label.clone(),
        );
        draft.summary = format!("Graduated from idea {label}");
        return Some(draft.finish(task));
    }

    // File-limit split / prerequisite split (automation-owned items take precedence).
    let recorded_split_kind = created.and_then(|r| r.source_kind.as_deref());
    let split_source_id = if matches!(recorded_split_kind, Some("file_limit_split" | "prerequisite")) {
        created.and_then(|r| r.source_work_item_id.as_deref())
    } else {
        pf.legacy_split_source.get(&task.id).map(String::as_str)
    };
    if task.source_automation_id.is_none()
        && (matches!(recorded_split_kind, Some("file_limit_split" | "prerequisite"))
            || pf.legacy_split_source.contains_key(&task.id))
    {
        let is_file_limit = recorded_split_kind != Some("prerequisite");
        let mut draft = ctx.draft(
            if is_file_limit {
                WorkProvenanceCreatorKind::FileLimitSplit
            } else {
                WorkProvenanceCreatorKind::Prerequisite
            },
            if is_file_limit {
                "File-limit split"
            } else {
                "Prerequisite"
            },
        );
        if !matches!(recorded_split_kind, Some("file_limit_split" | "prerequisite")) {
            draft.availability = WorkProvenanceAvailability::Recovered;
        }
        let relation = if is_file_limit {
            "file_limit_split"
        } else {
            "prerequisite"
        };
        let origin_row = split_source_id.and_then(|id| pf.items_by_id.get(id));
        let unavailable = split_source_id.is_some() && origin_row.is_none_or(|r| r.deleted);
        let label = origin_row
            .and_then(|r| short_id_label(r.short_id).or_else(|| Some(r.name.clone())))
            .unwrap_or_else(|| "unavailable item".to_owned());
        let prefix = if is_file_limit {
            "Split for file-count limit from "
        } else {
            "Prerequisite split from "
        };
        draft.push_text(prefix);
        draft.push_source(
            WorkProvenanceSource::SplitFollowup {
                relation: relation.into(),
                origin_work_item_id: split_source_id.map(str::to_owned),
                origin_short_id: origin_row.and_then(|r| r.short_id),
                origin_product_id: origin_row.map(|r| r.product_id.clone()),
                origin_name: origin_row.map(|r| r.name.clone()),
                proposal_id: None,
                attention_id: None,
                idea_id: None,
                unavailable,
            },
            label.clone(),
        );
        draft.summary = format!("{prefix}{label}");
        return Some(draft.default_actor("engine").finish(task));
    }

    // Attention-created follow-ups, revisions, and seeded designs.
    if via == CREATED_VIA_ATTENTION && task.source_automation_id.is_none() {
        let mat = pf.followups_by_task.get(&task.id);
        let is_followup = mat.is_some() || task.kind == TaskKind::Followup || task.origin_task_short_id.is_some();
        if is_followup {
            let mut draft = ctx.draft(WorkProvenanceCreatorKind::Followup, "Follow-up");
            let origin_row = mat
                .and_then(|m| m.source_task_id.as_deref())
                .and_then(|id| pf.items_by_id.get(id))
                .or_else(|| {
                    task.origin_task_short_id
                        .and_then(|s| pf.items_by_short.get(&(task.product_id.clone(), s)))
                });
            if draft.reason.is_none() {
                draft.reason = mat.and_then(|m| m.rationale.clone());
            }
            let unavailable = origin_row.is_none_or(|r| r.deleted);
            let label = origin_row
                .and_then(|r| short_id_label(r.short_id).or_else(|| Some(r.name.clone())))
                .or_else(|| short_id_label(task.origin_task_short_id));
            draft.summary = if let Some(label) = label {
                draft.push_text("Accepted follow-up from ");
                draft.push_source(
                    WorkProvenanceSource::SplitFollowup {
                        relation: "followup".into(),
                        origin_work_item_id: origin_row.map(|r| r.id.clone()),
                        origin_short_id: origin_row.and_then(|r| r.short_id).or(task.origin_task_short_id),
                        origin_product_id: origin_row.map(|r| r.product_id.clone()),
                        origin_name: origin_row.map(|r| r.name.clone()),
                        proposal_id: mat.and_then(|m| m.proposal_id.clone()),
                        attention_id: mat.map(|m| m.attention_id.clone()),
                        idea_id: None,
                        unavailable,
                    },
                    label.clone(),
                );
                format!("Accepted follow-up from {label}")
            } else {
                draft.push_text("Accepted follow-up");
                "Accepted follow-up".to_owned()
            };
            if let Some((pr_src, _)) = pr_source(origin_row.and_then(|r| r.pr_url.clone()), task.origin_pr_number) {
                draft.sources.push(pr_src);
            }
            return Some(draft.finish(task));
        }
        let mut draft = ctx.draft(WorkProvenanceCreatorKind::Attention, "Attention");
        draft.summary = if task.kind == TaskKind::Revision {
            if let Some(pid) = task.parent_task_id.as_deref() {
                let (src, label) = work_item_source(pid, pf);
                draft.push_text("Revision from attention on ");
                draft.push_source(src, label.clone());
                if let Some((pr_src, _)) = pr_source(
                    task.revision_parent_pr_url
                        .clone()
                        .or_else(|| pf.items_by_id.get(pid).and_then(|r| r.pr_url.clone())),
                    task.origin_pr_number,
                ) {
                    draft.sources.push(pr_src);
                }
                format!("Revision from attention on {label}")
            } else {
                draft.push_text("Revision from attention");
                "Revision from attention".to_owned()
            }
        } else {
            draft.push_text("Created from attention");
            "Created from attention".to_owned()
        };
        return Some(draft.finish(task));
    }

    None
}

fn try_assemble_automation_and_engine(ctx: &AssemblyContext<'_>) -> Option<WorkProvenance> {
    let via = ctx.via();
    let task = ctx.task;
    let pf = ctx.pf;

    // Merge-intent owner confirmation is engine-created work linked to the item awaiting a decision.
    if let Some((source_id, _, _)) = crate::merge::merge_intent_decision::parse_decision_provenance(via) {
        let mut draft = ctx.draft(WorkProvenanceCreatorKind::EngineAuto, "Boss engine");
        let (source, label) = work_item_source(source_id, pf);
        draft.push_text("Merge request awaiting owner confirmation for ");
        draft.push_source(source, label.clone());
        if let Some((pr, _)) = pr_source(
            pf.items_by_id.get(source_id).and_then(|r| r.pr_url.clone()),
            task.origin_pr_number,
        ) {
            draft.sources.push(pr);
        }
        draft.summary = format!("Merge request awaiting owner confirmation for {label}");
        return Some(draft.default_actor("engine").finish(task));
    }

    // Progression, Flag cleanup.
    if via.starts_with(CREATED_VIA_PROGRESSION_PREFIX) {
        let mut draft = ctx.draft(WorkProvenanceCreatorKind::Progression, "Progression");
        draft.summary = if via.starts_with(boss_protocol::CREATED_VIA_PROGRESSION_REBASE_PREFIX) {
            "Automatic rebase replacement by progression"
        } else {
            "Created by progression"
        }
        .to_owned();
        draft.push_text(&draft.summary.clone());
        if let Some(pid) = task.parent_task_id.as_deref() {
            let (src, _) = work_item_source(pid, pf);
            draft.sources.push(src);
        }
        return Some(draft.default_actor("progression").finish(task));
    }
    if let Some(flag_key) = via.strip_prefix(CREATED_VIA_FLAG_CLEANUP_PREFIX) {
        let mut draft = ctx.draft(WorkProvenanceCreatorKind::FlagCleanup, "Flag cleanup");
        draft.summary = format!("Feature-flag cleanup for `{flag_key}`");
        draft.push_text(&draft.summary.clone());
        if draft.reason.is_none() && !flag_key.is_empty() {
            draft.reason = Some(format!("flag {flag_key}"));
        }
        return Some(draft.finish(task));
    }

    // Automation-produced work.
    if let Some(auto_id) = task.source_automation_id.as_deref() {
        let mut draft = ctx.draft(WorkProvenanceCreatorKind::Automation, "Automation");
        let name = pf.automations.get(auto_id).cloned();
        let unavailable = name.is_none();
        if unavailable {
            draft.availability = WorkProvenanceAvailability::Unavailable;
        }
        let label = name.clone().unwrap_or_else(|| "deleted automation".to_owned());
        draft.push_text("Created by automation ");
        draft.push_source(
            WorkProvenanceSource::Automation {
                automation_id: auto_id.to_owned(),
                name,
                unavailable,
            },
            label.clone(),
        );
        draft.summary = format!("Created by automation {label}");
        return Some(draft.default_actor("engine").finish(task));
    }

    // External tracker sync.
    if via == CREATED_VIA_EXTERNAL_TRACKER_SYNC {
        let mut draft = ctx.draft(WorkProvenanceCreatorKind::ExternalTracker, "External tracker");
        draft.summary = if let Some(ext) = task.external_ref.as_ref() {
            let label = ext.canonical_id.clone();
            draft.push_text("Imported from ");
            draft.push_source(
                WorkProvenanceSource::ExternalTracker {
                    tracker_kind: ext.kind.clone(),
                    canonical_id: ext.canonical_id.clone(),
                    web_url: (!ext.web_url.is_empty()).then(|| ext.web_url.clone()),
                },
                label.clone(),
            );
            format!("Imported from {label}")
        } else {
            draft.push_text("Imported from external tracker");
            "Imported from external tracker".to_owned()
        };
        return Some(draft.default_actor("engine").finish(task));
    }

    None
}

fn try_assemble_coordinator(ctx: &AssemblyContext<'_>) -> Option<WorkProvenance> {
    let via = ctx.via();
    let task = ctx.task;
    let pf = ctx.pf;
    let created = ctx.created;

    let is_coordinator_created = via != CREATED_VIA_ENGINE_AUTO
        && (ctx.creator_actor.as_deref() == Some(LAST_STATUS_ACTOR_BOSS)
            || created.is_some_and(|r| r.coordinator_generation_id.is_some()));
    if !is_coordinator_created {
        return None;
    }

    let transport = created.and_then(|r| r.coordinator_transport.clone());
    let label = match transport.as_deref() {
        Some("chat") => "Coordinator chat",
        _ => "Coordinator",
    };
    let mut draft = ctx.draft(WorkProvenanceCreatorKind::CoordinatorChat, label);
    draft.summary = direct_creation_sentence(
        WorkProvenanceCreatorKind::CoordinatorChat,
        Some(via),
        task.kind.as_str(),
        None,
    );
    draft.push_text(&draft.summary.clone());
    draft.sources.push(WorkProvenanceSource::CoordinatorChat {
        session_id: created.and_then(|r| r.coordinator_session_id.clone()),
        generation_id: created.and_then(|r| r.coordinator_generation_id.clone()),
        message_id: created.and_then(|r| r.coordinator_message_id.clone()),
        sent_at: created.and_then(|r| r.coordinator_sent_at.clone()),
        transport,
    });
    if let Some(pid) = task.parent_task_id.as_deref() {
        let (src, _) = work_item_source(pid, pf);
        draft.sources.push(src);
        if let Some((pr_src, _)) = pr_source(
            task.revision_parent_pr_url
                .clone()
                .or_else(|| pf.items_by_id.get(pid).and_then(|r| r.pr_url.clone())),
            task.origin_pr_number,
        ) {
            draft.sources.push(pr_src);
        }
    }
    Some(draft.default_actor(LAST_STATUS_ACTOR_BOSS).finish(task))
}

fn try_assemble_human_and_cli(ctx: &AssemblyContext<'_>) -> Option<WorkProvenance> {
    let via = ctx.via();
    let task = ctx.task;
    let pf = ctx.pf;
    let created = ctx.created;
    let legacy_peer = ctx.legacy_peer();
    let legacy_worker_exec_id = match legacy_peer {
        Some(LegacyPeer::Worker { execution_id }) => Some(execution_id),
        _ => None,
    };

    // Worker/agent RPC or CLI create (never attributed to a human).
    if created.and_then(|r| r.source_kind.as_deref()) == Some("worker")
        || ctx.creator_actor.as_deref() == Some("worker")
        || legacy_worker_exec_id.is_some()
    {
        let mut draft = ctx.draft(WorkProvenanceCreatorKind::Worker, "Worker");
        let source_work_item_id = created.and_then(|r| r.source_work_item_id.as_deref());
        let source_execution_id = created
            .and_then(|r| r.source_execution_id.as_deref())
            .or(legacy_worker_exec_id);
        if let Some(src_id) = source_work_item_id {
            let (src, label) = work_item_source(src_id, pf);
            let noun = boss_protocol::work_item_kind_noun(task.kind.as_str());
            draft.push_text("Agent on ");
            draft.push_source(src, label.clone());
            draft.push_text(&format!(" created a {noun}"));
            draft.summary = format!("Agent on {label} created a {noun}");
            if let Some(exec_id) = source_execution_id {
                draft.sources.push(WorkProvenanceSource::WorkerExecution {
                    execution_id: exec_id.to_owned(),
                    work_item_id: Some(src_id.to_owned()),
                });
            }
        } else {
            draft.summary =
                direct_creation_sentence(WorkProvenanceCreatorKind::Worker, Some(via), task.kind.as_str(), None);
            draft.push_text(&draft.summary.clone());
            if let Some(exec_id) = source_execution_id {
                draft.sources.push(WorkProvenanceSource::WorkerExecution {
                    execution_id: exec_id.to_owned(),
                    work_item_id: None,
                });
            }
        }
        // Legacy worker creations recorded the coarse `human` actor in
        // `task_status_audit`; report `"worker"` rather than `"human"`.
        if legacy_worker_exec_id.is_some() {
            draft.creator_actor = Some("worker".to_owned());
        }
        return Some(draft.default_actor("worker").finish(task));
    }

    // Human macOS app. Require a creation record or audit evidence so old rows
    // with only `created_via = "mac_app"` keep legacy wording without "You".
    let has_human_app_evidence = match created.and_then(|r| r.source_kind.as_deref()) {
        Some("human_rpc") => true,
        Some(_) => false,
        None => created.is_some() || matches!(legacy_peer, Some(LegacyPeer::MacApp)),
    };
    if (via == CREATED_VIA_MAC_APP || via == "operator") && has_human_app_evidence {
        let mut draft = ctx.draft(WorkProvenanceCreatorKind::HumanApp, "macOS app");
        let sentence =
            direct_creation_sentence(WorkProvenanceCreatorKind::HumanApp, Some(via), task.kind.as_str(), None);
        draft.summary = if task.kind == TaskKind::Revision {
            revision_summary_with_parent(&sentence, task, pf, &mut draft.sources, &mut draft.parts)
        } else {
            draft.push_text(&sentence);
            sentence
        };
        return Some(draft.finish(task));
    }

    // Human CLI / bossctl. Require positive evidence that a person ran the
    // command (`source_kind = "human_rpc"` written at RPC create time, or a
    // legacy audit `basis` naming `peer=mac_app` or a `human_evidence=` token)
    // so unidentified socket processes are never labelled "You".
    let has_human_cli_evidence = match created.and_then(|r| r.source_kind.as_deref()) {
        Some("human_rpc") => true,
        Some(_) => false,
        None => ctx.legacy.is_some_and(|row| {
            matches!(parse_legacy_peer(&row.basis), Some(LegacyPeer::MacApp))
                || row
                    .basis
                    .split_whitespace()
                    .any(|token| token.strip_prefix("human_evidence=").is_some_and(|v| !v.is_empty()))
        }),
    };
    if (via == CREATED_VIA_CLI || via == CREATED_VIA_BOSSCTL)
        && ctx.creator_actor.as_deref() == Some(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
        && has_human_cli_evidence
    {
        let surface = if via == CREATED_VIA_BOSSCTL { "bossctl" } else { "CLI" };
        let mut draft = ctx.draft(WorkProvenanceCreatorKind::HumanCli, surface);
        let sentence =
            direct_creation_sentence(WorkProvenanceCreatorKind::HumanCli, Some(via), task.kind.as_str(), None);
        draft.summary = if task.kind == TaskKind::Revision {
            revision_summary_with_parent(&sentence, task, pf, &mut draft.sources, &mut draft.parts)
        } else {
            draft.push_text(&sentence);
            sentence
        };
        return Some(draft.finish(task));
    }

    None
}

fn try_assemble_engine_auto(ctx: &AssemblyContext<'_>) -> Option<WorkProvenance> {
    if ![CREATED_VIA_ENGINE_AUTO, CREATED_VIA_PLAN_RECOVERY].contains(&ctx.via()) {
        return None;
    }
    // Older items that only carry `created_via` with no creation record or
    // audit evidence fall through to `assemble_legacy_unknown` so they keep
    // their legacy wording.
    if ctx.created.is_none() && ctx.legacy.is_none() {
        return None;
    }
    let mut draft = ctx.draft(WorkProvenanceCreatorKind::EngineAuto, "Boss engine");
    draft.summary = match ctx.task.kind {
        TaskKind::Design if ctx.via() == CREATED_VIA_PLAN_RECOVERY => {
            "Design task created to recover a missing project plan".to_owned()
        }
        TaskKind::Design => "Automatically created design task for project".to_owned(),
        TaskKind::DesignPostmortem => "Automatically scheduled design postmortem".to_owned(),
        _ => "Created automatically by Boss engine".to_owned(),
    };
    draft.push_text(&draft.summary.clone());
    Some(draft.default_actor("engine").finish(ctx.task))
}

fn assemble_legacy_unknown(ctx: &AssemblyContext<'_>) -> WorkProvenance {
    let via = ctx.via();
    let mut draft = ctx.draft(WorkProvenanceCreatorKind::LegacyUnknown, "Unknown");
    let recorded_rpc = ctx
        .created
        .is_some_and(|r| r.source_kind.as_deref() == Some("unidentified_rpc"))
        || ctx
            .legacy
            .is_some_and(|row| row.basis.split_whitespace().any(|token| token.starts_with("peer=")));
    let (avail, summary) = if via == CREATED_VIA_UNKNOWN || via.is_empty() {
        (
            WorkProvenanceAvailability::Legacy,
            "Origin unavailable (legacy item)".to_owned(),
        )
    } else if recorded_rpc && (via == CREATED_VIA_CLI || via == CREATED_VIA_BOSSCTL) {
        (
            WorkProvenanceAvailability::Unavailable,
            direct_creation_sentence(
                WorkProvenanceCreatorKind::LegacyUnknown,
                Some(via),
                ctx.task.kind.as_str(),
                None,
            ),
        )
    } else {
        (
            WorkProvenanceAvailability::Unavailable,
            legacy_created_via_sentence(via),
        )
    };
    draft.availability = avail;
    draft.summary = summary.clone();
    draft.push_text(&summary);
    draft.finish(ctx.task)
}

fn revision_summary_with_parent(
    prefix: &str,
    task: &Task,
    pf: &Prefetch,
    sources: &mut Vec<WorkProvenanceSource>,
    parts: &mut Vec<WorkProvenancePart>,
) -> String {
    if let Some(pid) = task.parent_task_id.as_deref() {
        let (src, label) = work_item_source(pid, pf);
        parts.push(WorkProvenancePart::Text {
            text: format!("{prefix} for "),
        });
        let idx = sources.len();
        sources.push(src);
        parts.push(WorkProvenancePart::Source {
            source_index: idx,
            label: label.clone(),
        });
        if let Some((pr_src, _)) = pr_source(
            task.revision_parent_pr_url
                .clone()
                .or_else(|| pf.items_by_id.get(pid).and_then(|r| r.pr_url.clone())),
            task.origin_pr_number,
        ) {
            sources.push(pr_src);
        }
        format!("{prefix} for {label}")
    } else {
        parts.push(WorkProvenancePart::Text {
            text: prefix.to_owned(),
        });
        prefix.to_owned()
    }
}

fn build_provenance(task: &Task, draft: ProvenanceDraft) -> WorkProvenance {
    let summary = if draft.parts.is_empty() {
        draft.summary
    } else {
        draft
            .parts
            .iter()
            .map(|part| match part {
                WorkProvenancePart::Text { text } => text.as_str(),
                WorkProvenancePart::Source { label, .. } => label.as_str(),
                WorkProvenancePart::Timestamp { value } => value.as_str(),
            })
            .collect::<String>()
    };
    // Omit `parts` when it would only duplicate `summary` as plain text (no
    // inline source links or timestamps), keeping board snapshots compact.
    let compact_parts = if draft
        .parts
        .iter()
        .any(|p| !matches!(p, WorkProvenancePart::Text { .. }))
    {
        draft.parts
    } else {
        Vec::new()
    };
    WorkProvenance::builder()
        .creator_kind(draft.creator_kind)
        .creator_label(draft.creator_label)
        .created_at(&task.created_at)
        .summary(summary)
        .availability(draft.availability)
        .parts(compact_parts)
        .sources(draft.sources)
        .maybe_created_via((!task.created_via.trim().is_empty()).then(|| task.created_via.clone()))
        .maybe_creator_actor(draft.creator_actor)
        .maybe_reason(draft.reason)
        .build()
}

#[cfg(test)]
#[test]
fn pr_sources_use_shared_parser_for_suffixes_and_invalid_shapes() {
    for suffix in ["/files", "?diff=split", "#discussion_r42"] {
        let (source, label) = pr_source(Some(format!("https://github.com/acme/widget/pull/42{suffix}")), None).unwrap();
        assert_eq!(label, "PR #42");
        assert!(
            matches!(source, WorkProvenanceSource::PullRequest { number: Some(42), repo: Some(repo), .. } if repo == "acme/widget")
        );
    }
    let (source, _) = pr_source(Some("https://github.com/acme/widget/issues/42".into()), None).unwrap();
    assert!(matches!(
        source,
        WorkProvenanceSource::PullRequest {
            number: None,
            repo: None,
            ..
        }
    ));
}
