//! Resolve approved designs by document identity or recorded correction provenance.

use anyhow::Result;
use boss_protocol::{CreationTrigger, TaskKind};
use rusqlite::{Connection, Transaction};

use super::{backfill, correction_enabled, open_correction_in_tx, query_task, submitting_work_item_id};
use crate::chain_helpers::chain_root;
use crate::event_publish::PendingEvents;

pub(super) struct PopulatedDesign {
    pub id: String,
    pub pr_url: Option<String>,
    pub doc_path: Option<String>,
    correction_work_item_id: Option<String>,
}

pub(super) fn populated_designs(conn: &Connection) -> Result<Vec<PopulatedDesign>> {
    let mut stmt = conn.prepare(
        "SELECT d.id, COALESCE(d.pr_url, p.applied_pr_url), pr.design_doc_path,
                p.correction_work_item_id
         FROM tasks d
         JOIN project_plan_proposals p ON p.design_task_id = d.id
         JOIN projects pr ON pr.id = d.project_id
         WHERE d.kind = 'design' AND d.deleted_at IS NULL
           AND p.applied_plan_json IS NOT NULL AND TRIM(p.applied_plan_json) != ''
         ORDER BY d.created_at, d.id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(PopulatedDesign {
            id: row.get(0)?,
            pr_url: row.get(1)?,
            doc_path: row.get(2)?,
            correction_work_item_id: row.get(3)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn same_repository(left: &str, right: &str) -> bool {
    match (
        boss_github::pr_url::repo_from_pr_url_lenient(left),
        boss_github::pr_url::repo_from_pr_url_lenient(right),
    ) {
        (Some(left), Some(right)) => left.eq_ignore_ascii_case(right),
        _ => false,
    }
}

fn provenance_designs(conn: &Connection, root: &str, designs: &[PopulatedDesign]) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT co.chain_root_id FROM candidate_tasks c
         JOIN candidate_origins co ON co.candidate_id = c.id
         WHERE c.accepted_task_id = ?1",
    )?;
    let mut origins = stmt
        .query_map([root], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    let triggers = crate::creation_triggers::load(conn, &serde_json::to_string(&[root])?)?;
    if let Some(CreationTrigger::ReviewFindings { pr, .. }) = triggers.get(root)
        && let Some(pr_url) = pr.url.as_deref()
    {
        for design in designs {
            if design
                .pr_url
                .as_deref()
                .is_some_and(|url| crate::merge_evidence::same_binding(url, pr_url))
            {
                origins.push(design.id.clone());
            }
        }
    }
    Ok(origins)
}

/// Open only recorded follow-ups of a design, never ordinary tasks that cite it.
pub(crate) fn open_execution_correction_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    execution_id: &str,
) -> Result<()> {
    if !correction_enabled(tx)? {
        return Ok(());
    }
    let owner = submitting_work_item_id(tx, execution_id)?;
    let root = chain_root(tx, &owner)?;
    let Some(task) = query_task(tx, &root)? else {
        return Ok(());
    };
    if task.kind == TaskKind::Design {
        return Ok(());
    }
    let mapped: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_plan_entry_tasks WHERE task_id = ?1)",
        [&root],
        |row| row.get(0),
    )?;
    if mapped {
        return Ok(());
    }
    backfill::ensure_applied_plans(tx)?;
    let designs = populated_designs(tx)?;
    let origins = provenance_designs(tx, &root, &designs)?;
    for design in designs.iter().filter(|design| origins.contains(&design.id)) {
        open_correction_in_tx(tx, pending, &design.id, &root, task.pr_url.as_deref())?;
    }
    Ok(())
}

fn only(designs: &[PopulatedDesign], matches: impl Fn(&PopulatedDesign) -> bool) -> Option<&PopulatedDesign> {
    let mut found = designs.iter().filter(|design| matches(design));
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

fn references_pr(text: &str, url: &str) -> bool {
    text.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '<' | '>' | '`' | '"'))
        .any(|token| crate::merge_evidence::same_binding(token.trim_end_matches(['.', ',', ';']), url))
}

/// A gate-resolved correction can be submitted from any project, including none.
pub(crate) fn design_task_id_for_plan_submission(
    conn: &Connection,
    owner_task_id: String,
    kind: &str,
) -> Result<String> {
    if kind == TaskKind::Design.as_str() {
        return Ok(owner_task_id);
    }
    if !correction_enabled(conn)? {
        anyhow::bail!("project-plan proposals require a design task execution, got `{kind}`");
    }
    backfill::ensure_applied_plans(conn)?;
    let designs = populated_designs(conn)?;
    let root = chain_root(conn, &owner_task_id)?;
    if let Some(design) = only(&designs, |design| {
        design.correction_work_item_id.as_deref() == Some(&root)
    }) {
        return Ok(design.id.clone());
    }
    let origins = provenance_designs(conn, &root, &designs)?;
    if let Some(design) = only(&designs, |design| origins.contains(&design.id)) {
        return Ok(design.id.clone());
    }
    if let Some(task) = query_task(conn, &root)? {
        let text = format!("{}\n{}", task.name, task.description);
        if let Some(design) = only(&designs, |design| {
            design.pr_url.as_deref().is_some_and(|url| references_pr(&text, url))
                || (design
                    .doc_path
                    .as_deref()
                    .is_some_and(|path| !path.is_empty() && text.contains(path))
                    && task
                        .pr_url
                        .as_deref()
                        .zip(design.pr_url.as_deref())
                        .is_some_and(|(a, b)| same_repository(a, b)))
        }) {
            return Ok(design.id.clone());
        }
    }
    anyhow::bail!(
        "there are {} designs with plans and this follow-up does not identify one; name the design document and repository or design PR, or run the breakdown gate before submitting the correction",
        designs.len()
    )
}
