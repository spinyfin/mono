//! Resolve approved designs by document identity or recorded correction provenance.

use std::collections::HashMap;

use anyhow::Result;
use boss_protocol::{CreationTrigger, TaskKind};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::{backfill, correction_enabled, non_blank, open_correction_in_tx, query_task, submitting_work_item_id};
use crate::chain_helpers::chain_root;
use crate::event_publish::PendingEvents;

pub(super) struct PopulatedDesign {
    pub id: String,
    pub pr_url: Option<String>,
    pub doc_path: Option<String>,
    /// Effective document repository as a normalized `owner/repo` slug.
    pub doc_repo: Option<String>,
    correction_work_item_id: Option<String>,
}

impl PopulatedDesign {
    pub(super) fn in_repository(&self, repo_or_pr_url: &str) -> bool {
        let (Some(doc_repo), Some(other)) = (self.doc_repo.as_deref(), canonical_repo_slug(repo_or_pr_url)) else {
            return false;
        };
        doc_repo == other
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct RawPopulatedDesign {
    id: String,
    pr_url: Option<String>,
    task_doc_path: Option<String>,
    task_doc_repo: Option<String>,
    task_override_repo: Option<String>,
    project_id: String,
    project_doc_path: Option<String>,
    project_doc_repo: Option<String>,
    product_repo: Option<String>,
    product_design_repo: Option<String>,
    correction_work_item_id: Option<String>,
}

fn gate_target_key(work_item_root: &str) -> String {
    format!("project_plan_gate_target:{work_item_root}")
}

pub(super) fn record_gate_target_in_tx(tx: &Transaction<'_>, work_item_id: &str, design_task_id: &str) -> Result<()> {
    let root = chain_root(tx, work_item_id)?;
    tx.execute(
        "INSERT INTO metadata (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![gate_target_key(&root), design_task_id],
    )?;
    Ok(())
}

pub(super) fn clear_gate_target_in_tx(tx: &Transaction<'_>, work_item_id: &str) -> Result<()> {
    let root = chain_root(tx, work_item_id)?;
    tx.execute("DELETE FROM metadata WHERE key = ?1", [gate_target_key(&root)])?;
    Ok(())
}

fn gate_target_design_id(conn: &Connection, work_item_root: &str) -> Result<Option<String>> {
    conn.query_row(
        "SELECT value FROM metadata WHERE key = ?1",
        [gate_target_key(work_item_root)],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

fn effective_doc_repo(
    task_doc_repo: Option<String>,
    task_override_repo: Option<String>,
    project_doc_repo: Option<String>,
    product_repo: Option<String>,
    product_design_repo: Option<String>,
    single_design_in_project: bool,
) -> Option<String> {
    let pointer_repo =
        non_blank(task_doc_repo).or_else(|| single_design_in_project.then(|| non_blank(project_doc_repo)).flatten());
    let override_repo = non_blank(task_override_repo);
    let prod_repo = non_blank(product_repo);
    let design_repo = non_blank(product_design_repo);
    let raw = match pointer_repo {
        // The design detector fills pointer repo from the product code repo.
        // When that pointer only echoes `products.repo_remote_url`, resolve
        // the same way design tasks do: task override, then design_repo.
        Some(pointer) => {
            if prod_repo
                .as_deref()
                .is_some_and(|product_url| same_repository(&pointer, product_url))
            {
                Some(override_repo.or(design_repo).unwrap_or(pointer))
            } else {
                Some(pointer)
            }
        }
        None => override_repo.or(design_repo).or(prod_repo),
    };
    raw.and_then(|value| canonical_repo_slug(&value))
}

pub(super) fn populated_designs(conn: &Connection) -> Result<Vec<PopulatedDesign>> {
    let mut stmt = conn.prepare(
        "SELECT d.id,
                COALESCE(d.pr_url, p.applied_pr_url),
                d.doc_path,
                d.doc_repo_remote_url,
                d.repo_remote_url,
                pr.id,
                pr.design_doc_path,
                pr.design_doc_repo_remote_url,
                pd.repo_remote_url,
                pd.design_repo,
                p.correction_work_item_id
         FROM tasks d
         JOIN project_plan_proposals p ON p.design_task_id = d.id
         JOIN projects pr ON pr.id = d.project_id
         JOIN products pd ON pd.id = pr.product_id
         WHERE d.kind = 'design' AND d.deleted_at IS NULL
           AND p.applied_plan_json IS NOT NULL AND TRIM(p.applied_plan_json) != ''
         ORDER BY d.created_at, d.id",
    )?;
    let raw_rows: Vec<RawPopulatedDesign> = stmt
        .query_map([], |row| {
            Ok(RawPopulatedDesign::builder()
                .id(row.get::<_, String>(0)?)
                .maybe_pr_url(row.get::<_, Option<String>>(1)?)
                .maybe_task_doc_path(row.get::<_, Option<String>>(2)?)
                .maybe_task_doc_repo(row.get::<_, Option<String>>(3)?)
                .maybe_task_override_repo(row.get::<_, Option<String>>(4)?)
                .project_id(row.get::<_, String>(5)?)
                .maybe_project_doc_path(row.get::<_, Option<String>>(6)?)
                .maybe_project_doc_repo(row.get::<_, Option<String>>(7)?)
                .maybe_product_repo(row.get::<_, Option<String>>(8)?)
                .maybe_product_design_repo(row.get::<_, Option<String>>(9)?)
                .maybe_correction_work_item_id(row.get::<_, Option<String>>(10)?)
                .build())
        })?
        .collect::<rusqlite::Result<_>>()?;

    let mut project_counts: HashMap<String, usize> = HashMap::new();
    for row in &raw_rows {
        *project_counts.entry(row.project_id.clone()).or_default() += 1;
    }

    Ok(raw_rows
        .into_iter()
        .map(|row| {
            let single = project_counts.get(&row.project_id).copied().unwrap_or(0) == 1;
            let doc_path =
                non_blank(row.task_doc_path).or_else(|| single.then(|| non_blank(row.project_doc_path)).flatten());
            let doc_repo = effective_doc_repo(
                row.task_doc_repo,
                row.task_override_repo,
                row.project_doc_repo,
                row.product_repo,
                row.product_design_repo,
                single,
            );
            PopulatedDesign {
                id: row.id,
                pr_url: row.pr_url,
                doc_path,
                doc_repo,
                correction_work_item_id: row.correction_work_item_id,
            }
        })
        .collect())
}

pub(super) fn canonical_repo_slug(raw: &str) -> Option<String> {
    if let Some(repo) = boss_github::pr_url::repo_from_pr_url_lenient(raw) {
        return git_utils::repo_slug::canonical_slug(repo);
    }
    git_utils::repo_slug::canonical_slug(raw)
}

pub(super) fn same_repository(left: &str, right: &str) -> bool {
    match (canonical_repo_slug(left), canonical_repo_slug(right)) {
        (Some(left), Some(right)) => left == right,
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
    if let Some(target_id) = gate_target_design_id(conn, &root)?
        && designs.iter().any(|design| design.id == target_id)
    {
        return Ok(target_id);
    }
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
                        .is_some_and(|pr_url| design.in_repository(pr_url)))
        }) {
            return Ok(design.id.clone());
        }
    }
    anyhow::bail!(
        "there are {} designs with plans and this follow-up does not identify one; name the design document and repository or design PR, or run the breakdown gate before submitting the correction",
        designs.len()
    )
}
