//! Bind queue failure evidence and CI-fix revisions to the PR head and attempt they target.
use std::collections::{HashMap, HashSet};

use boss_protocol::{CREATED_VIA_CI_FIX_PREFIX, Task, TaskKind, TaskStatus};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};

use crate::schema_init::{table_exists, table_has_column};
use crate::{Result, collect_rows};

pub(crate) const MIGRATION_ID: &str = "20261204_0007_github_dequeue_identity";
pub(crate) const REVISION_CI_FIX_TARGET_MIGRATION_ID: &str = "20261204_0355_revision_ci_fix_target";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    if crate::schema_init::table_has_column(conn, "tasks", "github_dequeue_head_sha")? {
        return Ok(());
    }
    // No backfill: a merge intent's approved head is the head a person approved
    // (refreshable on rearm), not provably the head GitHub dequeued. Existing
    // events keep a NULL head and stay visible until a replay supplies one.
    conn.execute_batch("ALTER TABLE tasks ADD COLUMN github_dequeue_head_sha TEXT;")?;
    Ok(())
}

/// Structured CI-fix intent and targeted head/attempt columns on revision rows.
/// Pre-existing `ci-fix:<attempt_id>` rows keep `ci_fix_intent = 0` and fall
/// back to resolving their target head and status from `ci_remediations`.
pub(crate) fn migrate_revision_ci_fix_target(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "tasks", "ci_fix_intent")? {
        conn.execute_batch("ALTER TABLE tasks ADD COLUMN ci_fix_intent INTEGER NOT NULL DEFAULT 0;")?;
    }
    if !crate::schema_init::table_has_column(conn, "tasks", "ci_fix_target_head_sha")? {
        conn.execute_batch("ALTER TABLE tasks ADD COLUMN ci_fix_target_head_sha TEXT;")?;
    }
    if !crate::schema_init::table_has_column(conn, "tasks", "ci_fix_target_attempt_id")? {
        conn.execute_batch("ALTER TABLE tasks ADD COLUMN ci_fix_target_attempt_id TEXT;")?;
    }
    Ok(())
}

/// Structured CI-fix target persisted on a revision row.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RevisionCiFixTarget {
    pub ci_fix_intent: bool,
    pub target_head_sha: Option<String>,
    pub target_attempt_id: Option<String>,
}

/// Chain root's known failing/current PR head SHAs.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RootCiFailureHead {
    pub pr_head_sha: Option<String>,
    pub github_dequeue_head_sha: Option<String>,
}

/// Relevant `ci_remediations` row fields for matching a CI-fix revision against
/// its targeted attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CiFixAttemptRecord {
    pub work_item_id: String,
    pub head_sha_at_trigger: Option<String>,
    pub status: String,
}

fn non_empty_trimmed(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn normalize_trigger_pr_head(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with("trunk:") {
        return None;
    }
    let head = crate::merge_queue_rebounce_pr_head(trimmed).trim();
    (!head.is_empty()).then_some(head)
}

fn sql_placeholders(count: usize) -> String {
    vec!["?"; count].join(",")
}

/// Persist structured CI-fix intent and target head/attempt on a newly inserted
/// revision row. When `ci_fix` is true (or `created_via` is `ci-fix:*`, or a
/// target head/attempt is supplied) and no explicit target head SHA was passed,
/// resolves it from the referenced `ci_remediations` row or from the chain
/// root's current `pr_head_sha` / `github_dequeue_head_sha`.
pub(crate) fn persist_revision_ci_fix_target(
    conn: &Connection,
    revision_id: &str,
    root_id: &str,
    created_via: &str,
    requested: &RevisionCiFixTarget,
) -> Result<()> {
    let explicit_head = requested
        .target_head_sha
        .as_deref()
        .and_then(normalize_trigger_pr_head)
        .map(str::to_owned);
    let target_attempt_id = non_empty_trimmed(requested.target_attempt_id.as_deref()).or_else(|| {
        created_via
            .strip_prefix(CREATED_VIA_CI_FIX_PREFIX)
            .and_then(|s| non_empty_trimmed(Some(s)))
    });
    let ci_fix_intent = requested.ci_fix_intent
        || created_via.starts_with(CREATED_VIA_CI_FIX_PREFIX)
        || explicit_head.is_some()
        || target_attempt_id.is_some();
    if !ci_fix_intent || !table_has_column(conn, "tasks", "ci_fix_intent")? {
        return Ok(());
    }

    let mut target_head_sha = explicit_head;
    if target_head_sha.is_none()
        && let Some(attempt_id) = target_attempt_id.as_deref()
        && table_exists(conn, "ci_remediations")?
    {
        target_head_sha = conn
            .query_row(
                "SELECT NULLIF(TRIM(head_sha_at_trigger), '') FROM ci_remediations WHERE id = ?1",
                params![attempt_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten()
            .and_then(|raw| normalize_trigger_pr_head(&raw).map(str::to_owned));
    }
    if target_head_sha.is_none() {
        let has_dequeue_head = table_has_column(conn, "tasks", "github_dequeue_head_sha")?;
        let root_heads = if has_dequeue_head {
            conn.query_row(
                "SELECT NULLIF(TRIM(pr_head_sha), ''), NULLIF(TRIM(github_dequeue_head_sha), '')
                 FROM tasks WHERE id = ?1",
                params![root_id],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()?
        } else {
            conn.query_row(
                "SELECT NULLIF(TRIM(pr_head_sha), '') FROM tasks WHERE id = ?1",
                params![root_id],
                |row| Ok((row.get::<_, Option<String>>(0)?, None)),
            )
            .optional()?
        };
        if let Some((pr_head, dequeue_head)) = root_heads {
            target_head_sha = pr_head.or(dequeue_head);
        }
    }

    conn.execute(
        "UPDATE tasks
         SET ci_fix_intent = 1,
             ci_fix_target_head_sha = ?2,
             ci_fix_target_attempt_id = ?3
         WHERE id = ?1",
        params![revision_id, target_head_sha, target_attempt_id],
    )?;
    Ok(())
}

/// Pure matcher deciding whether one non-blocked open revision qualifies for
/// `has_in_progress_ci_fix_revision` on `root_id`.
///
/// Requires structured CI-fix intent (persisted `ci_fix_intent` or engine
/// `ci-fix:*` origin) — never accepts unrelated human-filed revisions — and
/// checks that the targeted PR head and/or remediation attempt match the
/// chain root's current failure.
pub(crate) fn revision_matches_current_ci_failure(
    rev_created_via: &str,
    rev_target: &RevisionCiFixTarget,
    root_id: &str,
    root_heads: &RootCiFailureHead,
    attempts_by_id: &HashMap<String, CiFixAttemptRecord>,
    latest_attempt_by_root: &HashMap<String, String>,
) -> bool {
    let is_engine_ci_fix = rev_created_via.starts_with(CREATED_VIA_CI_FIX_PREFIX);
    if !rev_target.ci_fix_intent && !is_engine_ci_fix {
        return false;
    }

    let target_attempt_id = rev_target.target_attempt_id.as_deref().or_else(|| {
        rev_created_via
            .strip_prefix(CREATED_VIA_CI_FIX_PREFIX)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    });

    let mut attempt_head: Option<&str> = None;
    if let Some(aid) = target_attempt_id {
        let Some(attempt) = attempts_by_id.get(aid) else {
            return false;
        };
        if attempt.work_item_id != root_id {
            return false;
        }
        if is_engine_ci_fix {
            if !matches!(attempt.status.as_str(), "pending" | "running") {
                return false;
            }
        } else {
            if attempt.status == "succeeded" {
                return false;
            }
            if latest_attempt_by_root.get(root_id).map(String::as_str) != Some(aid) {
                return false;
            }
        }
        attempt_head = attempt.head_sha_at_trigger.as_deref();
    }

    let attempt_is_trunk = attempt_head.is_some_and(|h| h.trim().starts_with("trunk:"));
    let normalized_explicit_head = rev_target
        .target_head_sha
        .as_deref()
        .and_then(normalize_trigger_pr_head);
    let normalized_attempt_head = attempt_head.and_then(normalize_trigger_pr_head);
    if let (Some(explicit_head), Some(att_head)) = (normalized_explicit_head, normalized_attempt_head)
        && explicit_head != att_head
    {
        return false;
    }

    let target_head_sha = normalized_explicit_head.or(normalized_attempt_head);
    let current_head = root_heads
        .pr_head_sha
        .as_deref()
        .or(root_heads.github_dequeue_head_sha.as_deref());

    if let Some(cur) = current_head {
        match target_head_sha {
            Some(target) => target == cur,
            None => attempt_is_trunk,
        }
    } else {
        true
    }
}

/// Set `has_in_progress_ci_fix_revision = true` on every chain-root task/chore
/// that has at least one non-blocked (`todo` or `active`) descendant revision
/// with structured CI-fix intent matching the root's current failing head and
/// remediation attempt.
pub(crate) fn attach_in_progress_ci_fix_revision_flag(
    conn: &Connection,
    tasks: &mut [Task],
    chores: &mut [Task],
    caller: &str,
) {
    for item in tasks.iter_mut().chain(chores.iter_mut()) {
        item.has_in_progress_ci_fix_revision = false;
    }
    if let Err(err) =
        crate::ci_continuation::attach_ci_continuation_state(conn, tasks.iter_mut().chain(chores.iter_mut()))
    {
        tracing::warn!(?err, "{caller}: failed to attach ci_continuation; ignoring");
    }

    let mut lookup: HashMap<String, (TaskKind, Option<String>)> = HashMap::new();
    for t in tasks.iter().chain(chores.iter()) {
        lookup.insert(t.id.clone(), (t.kind.clone(), t.parent_task_id.clone()));
    }
    fn walk_to_root(start: &str, lookup: &HashMap<String, (TaskKind, Option<String>)>) -> Option<String> {
        let mut cur = start.to_owned();
        for _ in 0..20 {
            let (kind, parent_id) = lookup.get(&cur)?;
            if *kind != TaskKind::Revision {
                return Some(cur);
            }
            cur = parent_id.clone()?;
        }
        None
    }

    let open_revisions: Vec<(String, String, String)> = tasks
        .iter()
        .filter(|t| t.kind == TaskKind::Revision && matches!(t.status, TaskStatus::Todo | TaskStatus::Active))
        .filter_map(|t| walk_to_root(&t.id, &lookup).map(|root_id| (t.id.clone(), t.created_via.clone(), root_id)))
        .collect();
    if open_revisions.is_empty() {
        return;
    }

    let matching_roots = match resolve_matching_ci_fix_roots(conn, &open_revisions) {
        Ok(roots) => roots,
        Err(err) => {
            tracing::warn!(
                ?err,
                "{caller}: failed to attach has_in_progress_ci_fix_revision; ignoring"
            );
            return;
        }
    };
    if matching_roots.is_empty() {
        return;
    }

    for task in tasks.iter_mut() {
        if task.kind != TaskKind::Revision && matching_roots.contains(&task.id) {
            task.has_in_progress_ci_fix_revision = true;
        }
    }
    for chore in chores.iter_mut() {
        if matching_roots.contains(&chore.id) {
            chore.has_in_progress_ci_fix_revision = true;
        }
    }
}

fn resolve_matching_ci_fix_roots(
    conn: &Connection,
    open_revisions: &[(String, String, String)],
) -> Result<HashSet<String>> {
    let mut targets_by_rev: HashMap<String, RevisionCiFixTarget> = HashMap::new();
    if table_has_column(conn, "tasks", "ci_fix_intent")? {
        let rev_ids: Vec<&str> = open_revisions.iter().map(|(id, _, _)| id.as_str()).collect();
        let placeholders = sql_placeholders(rev_ids.len());
        let sql = format!(
            "SELECT id, ci_fix_intent, NULLIF(TRIM(ci_fix_target_head_sha), ''), NULLIF(TRIM(ci_fix_target_attempt_id), '')
             FROM tasks
             WHERE id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = collect_rows(stmt.query_map(params_from_iter(rev_ids.iter().copied()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)? != 0,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?)?;
        for (id, ci_fix_intent, target_head_sha, target_attempt_id) in rows {
            targets_by_rev.insert(
                id,
                RevisionCiFixTarget {
                    ci_fix_intent,
                    target_head_sha,
                    target_attempt_id,
                },
            );
        }
    }

    let candidates: Vec<(&str, &str, &str, RevisionCiFixTarget)> = open_revisions
        .iter()
        .filter_map(|(rev_id, created_via, root_id)| {
            let target = targets_by_rev.remove(rev_id).unwrap_or_default();
            if target.ci_fix_intent || created_via.starts_with(CREATED_VIA_CI_FIX_PREFIX) {
                Some((rev_id.as_str(), created_via.as_str(), root_id.as_str(), target))
            } else {
                None
            }
        })
        .collect();
    if candidates.is_empty() {
        return Ok(HashSet::new());
    }

    let root_ids: Vec<&str> = candidates
        .iter()
        .map(|(_, _, root_id, _)| *root_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let root_placeholders = sql_placeholders(root_ids.len());
    let has_dequeue_head = table_has_column(conn, "tasks", "github_dequeue_head_sha")?;
    let root_sql = if has_dequeue_head {
        format!(
            "SELECT id, NULLIF(TRIM(pr_head_sha), ''), NULLIF(TRIM(github_dequeue_head_sha), '')
             FROM tasks
             WHERE id IN ({root_placeholders})"
        )
    } else {
        format!(
            "SELECT id, NULLIF(TRIM(pr_head_sha), ''), NULL
             FROM tasks
             WHERE id IN ({root_placeholders})"
        )
    };
    let mut root_heads_by_id: HashMap<String, RootCiFailureHead> = HashMap::new();
    let mut stmt = conn.prepare(&root_sql)?;
    let root_rows = collect_rows(stmt.query_map(params_from_iter(root_ids.iter().copied()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    })?)?;
    for (id, pr_head_sha, github_dequeue_head_sha) in root_rows {
        root_heads_by_id.insert(
            id,
            RootCiFailureHead {
                pr_head_sha,
                github_dequeue_head_sha,
            },
        );
    }

    let mut attempts_by_id: HashMap<String, CiFixAttemptRecord> = HashMap::new();
    let mut latest_attempt_by_root: HashMap<String, String> = HashMap::new();
    if table_exists(conn, "ci_remediations")? {
        let explicit_attempt_ids: Vec<&str> = candidates
            .iter()
            .filter_map(|(_, created_via, _, target)| {
                target.target_attempt_id.as_deref().or_else(|| {
                    created_via
                        .strip_prefix(CREATED_VIA_CI_FIX_PREFIX)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
            })
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let (attempt_sql, bind_params): (String, Vec<&str>) = if explicit_attempt_ids.is_empty() {
            (
                format!(
                    "SELECT id, work_item_id, NULLIF(TRIM(head_sha_at_trigger), ''), status
                     FROM ci_remediations
                     WHERE work_item_id IN ({root_placeholders})
                     ORDER BY created_at DESC, rowid DESC"
                ),
                root_ids.clone(),
            )
        } else {
            let attempt_placeholders = sql_placeholders(explicit_attempt_ids.len());
            let mut params_vec = root_ids.clone();
            params_vec.extend(explicit_attempt_ids.iter().copied());
            (
                format!(
                    "SELECT id, work_item_id, NULLIF(TRIM(head_sha_at_trigger), ''), status
                     FROM ci_remediations
                     WHERE work_item_id IN ({root_placeholders}) OR id IN ({attempt_placeholders})
                     ORDER BY created_at DESC, rowid DESC"
                ),
                params_vec,
            )
        };
        let mut stmt = conn.prepare(&attempt_sql)?;
        let attempt_rows = collect_rows(stmt.query_map(params_from_iter(bind_params.iter().copied()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?)?;
        for (id, work_item_id, head_sha_at_trigger, status) in attempt_rows {
            latest_attempt_by_root
                .entry(work_item_id.clone())
                .or_insert_with(|| id.clone());
            attempts_by_id.insert(
                id,
                CiFixAttemptRecord {
                    work_item_id,
                    head_sha_at_trigger,
                    status,
                },
            );
        }
    }

    let mut matching_roots = HashSet::new();
    let empty_heads = RootCiFailureHead::default();
    for (_, created_via, root_id, target) in &candidates {
        let root_heads = root_heads_by_id.get(*root_id).unwrap_or(&empty_heads);
        if revision_matches_current_ci_failure(
            created_via,
            target,
            root_id,
            root_heads,
            &attempts_by_id,
            &latest_attempt_by_root,
        ) {
            matching_roots.insert((*root_id).to_owned());
        }
    }
    Ok(matching_roots)
}

impl crate::WorkDb {
    /// Enrich a previously stored event on replay without reviving a cleared
    /// departure or attributing it to a later merge attempt. Returns `true`
    /// when the stored dequeue head moved so callers can invalidate board
    /// state even when no standing merge request remains active.
    pub fn reconcile_github_dequeue_head(
        &self,
        work_item_id: &str,
        pr_url: &str,
        event_created_at: i64,
        head_sha: &str,
    ) -> Result<bool> {
        let changed = self.connect()?.execute(
            "UPDATE tasks SET github_dequeue_head_sha = ?4
             WHERE id = ?1 AND github_dequeue_pr_url = ?2 AND github_dequeue_at = ?3
               AND github_dequeue_head_sha IS NOT ?4",
            rusqlite::params![work_item_id, pr_url, event_created_at, head_sha],
        )?;
        Ok(changed > 0)
    }
}

#[cfg(test)]
mod tests {
    use crate::WorkItemPatch;
    use crate::test_support::{create_test_chore_manual, create_test_product_named};

    #[test]
    fn upgrade_leaves_existing_dequeue_head_unknown() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE tasks (id TEXT, github_dequeue_pr_url TEXT, github_dequeue_at INTEGER, github_dequeue_reason TEXT);
             CREATE TABLE merge_intents (work_item_id TEXT, pr_url TEXT, last_dequeue_at INTEGER, approved_head_sha TEXT, automatic_merges INTEGER);
             INSERT INTO tasks VALUES ('item', 'pr', 100, 'failed_checks');
             INSERT INTO merge_intents VALUES ('item', 'pr', 100, 'approved-but-not-dequeued', 0);",
        ).unwrap();
        super::migrate(&conn).unwrap();
        let head: Option<String> = conn
            .query_row("SELECT github_dequeue_head_sha FROM tasks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(head, None);
    }

    #[test]
    fn queue_failure_is_bound_to_its_head_and_attempt() {
        let db = crate::test_support::open_with_cached_schema(":memory:".into()).unwrap();
        let product = create_test_product_named(&db, "CI identity");
        let task = create_test_chore_manual(&db, product.id.clone(), "Recovered CI");
        let pr = "https://github.com/example/repo/pull/42";
        db.update_work_item(
            &task.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr.into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = 'old', ci_required_state = 'success' WHERE id = ?1",
                [&task.id],
            )
            .unwrap();
        let state = || {
            db.get_work_tree(&product.id)
                .unwrap()
                .chores
                .into_iter()
                .find(|t| t.id == task.id)
                .unwrap()
                .merge_blocking_state
        };
        db.record_merge_intent(&task.id, pr, Some("old")).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = '1' WHERE work_item_id = ?1",
                [&task.id],
            )
            .unwrap();
        db.note_merge_intent_left_queue_at_head(&task.id, pr, "failed_checks", 100, Some("old"))
            .unwrap();
        assert_eq!(
            state().unwrap().kind,
            "queue_rejected_ci",
            "green PR checks do not erase same-head queue failure"
        );
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = 'new', ci_required_state = 'success' WHERE id = ?1",
                [&task.id],
            )
            .unwrap();
        assert!(state().is_none(), "a newer green head supersedes the queue failure");
        db.note_merge_intent_left_queue_at_head(&task.id, pr, "failed_checks", 100, Some("old"))
            .unwrap();
        assert!(
            state().is_none(),
            "timeline replay cannot assign an old failure to the new head"
        );
        db.note_merge_intent_left_queue_at_head(&task.id, pr, "failed_checks", 200, Some("new"))
            .unwrap();
        assert_eq!(state().unwrap().kind, "queue_rejected_ci");
        db.reconcile_github_dequeue_head(&task.id, pr, 100, "old").unwrap();
        assert_eq!(
            state().unwrap().kind,
            "queue_rejected_ci",
            "older attempt cannot overwrite new evidence"
        );
        db.record_merge_intent(&task.id, pr, Some("new")).unwrap();
        assert!(
            state().is_none(),
            "a new merge attempt clears the old rejection even on the same head"
        );
        db.reconcile_github_dequeue_head(&task.id, pr, 200, "new").unwrap();
        assert!(state().is_none(), "replay does not revive a cleared departure");
        // A human revision can end the standing request while the timeline
        // still contains its old dequeue. Legacy rows learn the exact head
        // from replay rather than guessing from today's successful checks.
        db.connect()
            .unwrap()
            .execute("DELETE FROM merge_intents WHERE work_item_id = ?1", [&task.id])
            .unwrap();
        db.note_merge_intent_left_queue_at_head(&task.id, pr, "failed_checks", 100, None)
            .unwrap();
        assert_eq!(
            state().unwrap().kind,
            "queue_rejected_ci",
            "unknown identity is not evidence of recovery"
        );
        db.reconcile_github_dequeue_head(&task.id, pr, 100, "old").unwrap();
        assert!(
            state().is_none(),
            "ended automatic repair does not override a newer green head"
        );
    }
}
