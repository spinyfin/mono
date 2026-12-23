//! Deterministic work-derived captions; no model calls or lifecycle transitions.
use super::*;

pub(super) fn project(conn: &Connection, thread: &CoordinatorThreadSummary) -> Result<String> {
    // Include descendant revisions and project design/child tasks when looking
    // for human questions. UNION terminates even with malformed cyclic ancestry.
    let question: Option<Option<i64>> = conn
        .query_row(
            "WITH RECURSIVE linked(id) AS (
            SELECT target_id FROM coordinator_thread_links WHERE thread_id=?1
            AND target_kind IN ('work_item','project')
            UNION SELECT t.id FROM tasks t JOIN coordinator_thread_links l ON l.target_id=t.project_id
                WHERE l.thread_id=?1 AND l.target_kind='project' AND t.deleted_at IS NULL
            UNION SELECT t.id FROM tasks t JOIN linked p ON t.parent_task_id=p.id
                WHERE t.kind='revision' AND t.deleted_at IS NULL
         ) SELECT t.short_id FROM operator_questions q
           JOIN linked l ON l.id=q.work_item_id LEFT JOIN tasks t ON t.id=q.work_item_id
           WHERE q.status='open' ORDER BY q.created_at,q.id LIMIT 1",
            [&thread.id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(short_id) = question {
        return Ok(short_id.map_or_else(
            || "Needs attention · question open".into(),
            |id| format!("Needs attention · T{id} question open"),
        ));
    }
    // A status the operator set by hand outranks derived captions, but never an
    // open question.
    let manual: Option<String> = conn
        .query_row(
            "SELECT manual_status_line FROM coordinator_threads WHERE id=?1",
            [&thread.id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if let Some(line) = manual {
        return Ok(line);
    }
    let running: Option<String> = conn
        .query_row(
            "SELECT status_line FROM coordinator_thread_agent_activity WHERE thread_id=?1 AND status_line!=''",
            [&thread.id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(line) = running {
        return Ok(line);
    }
    let mut projects: Vec<_> = thread
        .links
        .iter()
        .filter(|l| l.target_kind == CoordinatorThreadLinkKind::Project)
        .collect();
    projects.sort_by_key(|l| (Some(&l.target_id) != thread.primary_project_id.as_ref(), &l.target_id));
    let mut tasks = Vec::new();
    for link in thread
        .links
        .iter()
        .filter(|l| l.target_kind == CoordinatorThreadLinkKind::WorkItem)
    {
        if let Some(task) = query_task(conn, &link.target_id)? {
            tasks.push(task);
        }
    }
    // A tombstone is finished work, whatever status it was deleted in.
    let finished = |t: &Task| t.deleted_at.is_some() || t.status.is_terminal();
    tasks.sort_by_key(|t| (finished(t), t.deleted_at.is_some(), t.id.clone()));
    let unfinished = unfinished_line(conn, tasks.iter().filter(|t| !finished(t)))?;
    // Prefer an unfinished project over a completed sibling.
    let mut completed = None;
    for link in projects {
        let Some(p) = query_project(conn, &link.target_id)? else {
            continue;
        };
        let line = project_line(conn, &p)?;
        if !matches!(p.status, ProjectStatus::Done | ProjectStatus::Archived) {
            // A project that is not active yet must not hide a running item.
            if p.status != ProjectStatus::Active
                && let Some(running) = unfinished.as_ref().filter(|line| line.running)
            {
                return Ok(bounded(&running.text));
            }
            return Ok(bounded(&line));
        }
        completed.get_or_insert(line);
    }
    if let Some(line) = unfinished {
        return Ok(bounded(&line.text));
    }
    if let Some(line) = completed {
        return Ok(bounded(&line));
    }
    if let Some(task) = tasks.first() {
        return Ok(bounded(&task_line(conn, task)?));
    }
    // Subagent live state and conversational outcomes are owned by the chat
    // reconciler, not WorkDb. Preserve its latest caption when no work is linked.
    Ok(thread.status_line.clone())
}

struct UnfinishedLine {
    text: String,
    running: bool,
}

/// One item keeps its own caption; several are counted by state, running
/// first, so a queued item never hides a running one.
fn unfinished_line<'a>(conn: &Connection, tasks: impl Iterator<Item = &'a Task>) -> Result<Option<UnfinishedLine>> {
    const ORDER: [&str; 5] = ["Running", "Merging", "In review", "Blocked", "Queued"];
    let mut lines = tasks.map(|t| task_line(conn, t)).collect::<Result<Vec<_>>>()?;
    let state = |line: &str| line.split(" · ").next().unwrap_or_default().to_owned();
    let running = lines.iter().any(|line| state(line) == ORDER[0]);
    if lines.len() < 2 {
        return Ok(lines.pop().map(|text| UnfinishedLine { text, running }));
    }
    let text = ORDER
        .iter()
        .filter_map(|name| {
            let count = lines.iter().filter(|line| state(line) == *name).count();
            (count > 0).then(|| format!("{count} {}", name.to_lowercase()))
        })
        .collect::<Vec<_>>()
        .join(" · ");
    Ok(Some(UnfinishedLine { text, running }))
}

fn project_line(conn: &Connection, project: &Project) -> Result<String> {
    let mut stmt = conn.prepare(
        "SELECT id FROM tasks WHERE project_id=?1 AND deleted_at IS NULL
        AND kind != 'revision' ORDER BY created_at DESC,id DESC",
    )?;
    let ids = stmt
        .query_map([&project.id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut tasks = crate::query_ensure::query_tasks(conn, &ids)?;
    tasks.sort_by(|a, b| (&b.created_at, &b.id).cmp(&(&a.created_at, &a.id)));
    if !matches!(project.status, ProjectStatus::Done | ProjectStatus::Archived)
        && let Some(design) = tasks
            .iter()
            .find(|t| t.kind == TaskKind::Design && !t.status.is_terminal())
    {
        let line = task_line(conn, design)?;
        return Ok(format!("Design {}", line[..1].to_lowercase() + &line[1..]));
    }
    let children: Vec<_> = tasks.iter().filter(|t| t.kind != TaskKind::Design).collect();
    let total = children.len();
    let done = children.iter().filter(|t| t.status == TaskStatus::Done).count();
    let active = children.iter().filter(|t| t.status == TaskStatus::Active).count();
    Ok(match project.status {
        ProjectStatus::Done => format!("Done · {done}/{total} tasks complete"),
        ProjectStatus::Archived => "Archived".into(),
        ProjectStatus::Planned => format!("Planned · {done}/{total} tasks done"),
        ProjectStatus::Blocked => format!("Blocked · {done}/{total} tasks done"),
        ProjectStatus::Active => format!("Active · {done}/{total} tasks done ({active} running)"),
    })
}

fn task_line(conn: &Connection, task: &Task) -> Result<String> {
    let pr = task.pr_url.as_deref().and_then(crate::pr_state::stored_pr_number);
    let suffix = pr.map(|n| format!(" · PR #{n}")).unwrap_or_default();
    if task.deleted_at.is_some() {
        return Ok("Deleted".into());
    }
    if task.status.is_terminal() {
        return Ok(if task.status == TaskStatus::Archived {
            "Archived".into()
        } else {
            format!("Done{suffix}")
        });
    }
    let mut ids = crate::chain_helpers::collect_chain_revision_ids(conn, &task.id)?;
    ids.push(task.id.clone());
    let running: Option<Option<String>> = conn.query_row(
        "SELECT driver FROM work_executions WHERE work_item_id IN (SELECT value FROM json_each(?1))
         AND status='running' AND kind IN ('task_implementation','revision_implementation','project_design','product_design')
         ORDER BY created_at DESC,id DESC LIMIT 1", [serde_json::to_string(&ids)?], |r| r.get(0),
    ).optional()?;
    if let Some(driver) = running {
        return Ok(driver.map_or_else(|| "Running".into(), |d| format!("Running · {d}")));
    }
    Ok(match task.status {
        TaskStatus::Todo => "Queued".into(),
        TaskStatus::Active => task
            .driver
            .as_ref()
            .map_or_else(|| "Running".into(), |d| format!("Running · {d}")),
        TaskStatus::Blocked => "Blocked".into(),
        TaskStatus::InReview => {
            let merging = task
                .merge_queue_state
                .as_deref()
                .is_some_and(|s| matches!(s, "queued" | "merging" | "auto_merge_enabled"));
            format!("{}{suffix}", if merging { "Merging" } else { "In review" })
        }
        TaskStatus::Done | TaskStatus::Archived => unreachable!("terminal states returned above"),
    })
}

fn bounded(line: &str) -> String {
    line.chars().take(80).collect()
}
