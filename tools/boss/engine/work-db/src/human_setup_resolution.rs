//! Atomic coordinator verdicts and PR lifecycle for required human setup.
use super::*;
use crate::gatekeeper_guard::{ACTOR, refuse};
use boss_protocol::{GatekeeperEvent, GatekeeperOutcome, GatekeeperRefusal, GatekeeperResolution};

fn scoped_human_task(conn: &Connection, event: &GatekeeperEvent, origin: &Task, selector: &str) -> Result<Task> {
    let task = crate::gatekeeper_dependency_edges::resolve_edge_task_in_event(conn, event, selector, false)?;
    anyhow::ensure!(
        task.product_id == origin.product_id
            && task.project_id == origin.project_id
            && task.human_driven
            && !task.status.is_terminal(),
        "setup must reuse an open human task in the same project"
    );
    Ok(task)
}

fn existing_setup(
    conn: &Connection,
    event: &GatekeeperEvent,
    origin: &Task,
    pr: &str,
    name: &str,
    explicit: Option<&str>,
) -> Result<Option<Task>> {
    let mapped: Option<String> = conn
        .query_row(
            "SELECT p.task_id FROM required_human_setup_prs p JOIN tasks t ON t.id = p.task_id
         WHERE p.product_id = ?1 AND p.pr_url = ?2 AND t.deleted_at IS NULL AND t.status NOT IN ('done', 'archived')",
            params![origin.product_id, pr],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(id) = mapped {
        let task = scoped_human_task(conn, event, origin, &id)?;
        if let Some(selector) = explicit {
            anyhow::ensure!(
                scoped_human_task(conn, event, origin, selector)?.id == task.id,
                "this PR already has an open setup task; update that task"
            );
        }
        return Ok(Some(task));
    }
    if let Some(selector) = explicit {
        return scoped_human_task(conn, event, origin, selector).map(Some);
    }
    let ids = {
        let mut stmt = conn.prepare("SELECT id FROM tasks WHERE product_id = ?1 AND project_id IS ?2
            AND human_driven = 1 AND deleted_at IS NULL AND status NOT IN ('done', 'archived') AND lower(trim(name)) = lower(trim(?3))")?;
        stmt.query_map(params![origin.product_id, origin.project_id, name], |r| {
            r.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    anyhow::ensure!(
        ids.len() <= 1,
        "multiple human tasks match this setup; select the plan task with --existing-task"
    );
    ids.first()
        .map(|id| scoped_human_task(conn, event, origin, id))
        .transpose()
}

impl WorkDb {
    pub(crate) fn resolve_required_human_setup_in_tx(
        &self,
        tx: &rusqlite::Transaction<'_>,
        pending: &mut PendingEvents,
        event: &GatekeeperEvent,
        summary: &str,
        outcome: Option<&GatekeeperOutcome>,
        resolution: &GatekeeperResolution,
    ) -> Result<(Vec<String>, serde_json::Value)> {
        anyhow::ensure!(
            crate::human_setup::enabled(tx)?,
            "required human setup tasks are disabled"
        );
        let GatekeeperResolution::RequiredHumanSetup {
            setup,
            existing_task_id,
        } = resolution
        else {
            return Err(refuse(
                GatekeeperRefusal::InvalidResolution,
                "Required human setup needs an accept or reject verdict.",
            ));
        };
        let payload: serde_json::Value = serde_json::from_str(&event.original_payload_json)?;
        let gap_id = payload["gap_id"].as_str().context("setup event has no gap")?;
        let current: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM required_human_setup_reviews WHERE gap_id = ?1 AND event_id = ?2 AND verdict IS NULL)", params![gap_id, event.id], |r| r.get(0))?;
        anyhow::ensure!(current, "setup review is no longer current");
        let mut released = Vec::new();
        let task_id = if let Some(setup) = setup {
            setup.validate().map_err(anyhow::Error::msg)?;
            let pr = payload["origin_pr_url"]
                .as_str()
                .and_then(boss_github::pr_url::canonical_pr_url)
                .context("setup requires an implementation PR")?;
            let origin = query_task(tx, &event.work_item_id)?.context("setup origin disappeared")?;
            let root_id = crate::chain_helpers::chain_root(tx, &origin.id)?;
            let root = query_task(tx, &root_id)?.context("setup root disappeared")?;
            anyhow::ensure!(
                root.pr_url
                    .as_deref()
                    .and_then(boss_github::pr_url::canonical_pr_url)
                    .as_deref()
                    == Some(&pr),
                "implementation PR changed; review again"
            );
            let closed: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM required_human_setup_prs WHERE product_id = ?1 AND pr_url = ?2 AND closed_unmerged = 1)", params![origin.product_id, pr], |r| r.get(0))?;
            anyhow::ensure!(!closed, "implementation PR closed without merging");
            let mut created_now = false;
            let gate = match existing_setup(tx, event, &origin, &pr, &setup.action, existing_task_id.as_deref())? {
                Some(task) => task,
                None => {
                    created_now = true;
                    let provenance = crate::work_provenance::CreationProvenance::builder()
                        .source_kind("human_prerequisite")
                        .gatekeeper_event_id(&event.id)
                        .handled_work_item_id(&origin.id)
                        .source_work_item_id(&origin.id)
                        .source_pr_url(&pr)
                        .build();
                    crate::prerequisite_question::insert_prerequisite_in_tx(
                        tx,
                        &origin,
                        (&setup.action, &setup.nonfunctional_without),
                        true,
                        (
                            &provenance,
                            boss_protocol::CreationTrigger::GatekeeperAction {
                                gatekeeper_event_id: event.id.clone(),
                            },
                        ),
                        crate::task_status_audit::WriteAttribution {
                            actor: ACTOR,
                            provenance: Some(&event.id),
                        },
                    )?
                }
            };
            let description =
                boss_engine_proposal_validation::human_setup::task_description(&gate.description, &pr, setup);
            self.update_task_in_tx(
                tx,
                pending,
                &gate.id,
                WorkItemPatch {
                    description: Some(description),
                    autostart: Some(false),
                    ..Default::default()
                },
                crate::task_status_audit::WriteAttribution {
                    actor: ACTOR,
                    provenance: Some(&event.id),
                },
            )?;
            // Whether this feature created the task is a fact about the task:
            // a later PR mapped onto a created task inherits it, while a plan
            // task merged into stays pre-existing.
            let created = created_now
                || tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM required_human_setup_prs WHERE task_id = ?1 AND created_task = 1)",
                    [&gate.id],
                    |r| r.get::<_, bool>(0),
                )?;
            tx.execute(
                "INSERT INTO required_human_setup_prs(product_id, pr_url, task_id, created_task) VALUES (?1, ?2, ?3, ?4)
                ON CONFLICT(product_id, pr_url) DO UPDATE SET task_id = excluded.task_id, created_task = excluded.created_task",
                params![origin.product_id, pr, gate.id, created],
            )?;
            for selector in &setup.waiting_work_items {
                let dependent =
                    crate::gatekeeper_dependency_edges::resolve_edge_task_in_event(tx, event, selector, false)?;
                anyhow::ensure!(
                    dependent.product_id == origin.product_id
                        && dependent.project_id == origin.project_id
                        && !dependent.status.is_terminal(),
                    "setup dependents must be unfinished work in the same project"
                );
                let (_, reaped) = crate::dep_helpers::add_dependency_edge_in_tx_as_actor(
                    pending,
                    tx,
                    &dependent.id,
                    &gate.id,
                    RELATION_BLOCKS,
                    &now_string(),
                    ACTOR,
                )?;
                released.extend(reaped.map(|e| e.id));
            }
            Some(gate.id)
        } else {
            anyhow::ensure!(existing_task_id.is_none(), "rejection cannot select a setup task");
            None
        };
        let verdict = if setup.is_some() { "accepted" } else { "rejected" };
        tx.execute("UPDATE required_human_setup_reviews SET verdict = ?2, reason = ?3, task_id = ?4, setup_json = COALESCE(?5, setup_json) WHERE gap_id = ?1",
            params![gap_id, verdict, summary, task_id, setup.as_ref().map(serde_json::to_string).transpose()?])?;
        tx.execute("UPDATE gatekeeper_events SET state = 'resolved', disposition = 'answered', decision_summary = ?2, resolved_at = ?3 WHERE id = ?1", params![event.id, summary, now_string()])?;
        // Keep rejection and acceptance visible with the original gap, without
        // replacing or closing that gap's independent scope-disposition record.
        let note = format!(
            "\n\nRequired human setup {verdict}: {summary}{}",
            task_id
                .as_ref()
                .map(|id| format!("\nSetup task: [Open task](boss-work-item://reveal/{id})"))
                .unwrap_or_default()
        );
        tx.execute(
            "UPDATE tasks SET description = description || ?2, updated_at = ?3 WHERE id = ?1",
            params![event.work_item_id, note, now_string()],
        )?;
        stage_task_board_change(pending, tx, &event.work_item_id)?;
        Ok((
            released,
            serde_json::json!({"verdict": verdict, "gap_id": gap_id, "task_id": task_id, "outcome": outcome, "summary": summary}),
        ))
    }

    /// The close of a PR observed through the row that owns it.
    pub(crate) fn archive_human_setup_for_closed_pr_in_tx(
        &self,
        tx: &rusqlite::Transaction<'_>,
        pending: &mut PendingEvents,
        origin: &Task,
        pr: &str,
    ) -> Result<()> {
        let canonical = boss_github::pr_url::canonical_pr_url;
        if origin.pr_url.as_deref().and_then(canonical) != canonical(pr) {
            return Ok(());
        }
        self.close_human_setup_pr_in_tx(tx, pending, &origin.product_id, &origin.id, pr)
    }

    /// Record that `pr` closed unmerged and retire what it asked for: a task
    /// this feature created is archived once no other live PR needs it, and a
    /// task that already existed stays open without this PR's setup section.
    fn close_human_setup_pr_in_tx(
        &self,
        tx: &rusqlite::Transaction<'_>,
        pending: &mut PendingEvents,
        product_id: &str,
        chain_root_id: &str,
        pr: &str,
    ) -> Result<()> {
        if !crate::human_setup::enabled(tx)? {
            return Ok(());
        }
        let Some(pr) = boss_github::pr_url::canonical_pr_url(pr) else {
            return Ok(());
        };
        if crate::merge_evidence::read_current(tx, chain_root_id)?.is_some() {
            return Ok(());
        }
        tx.execute(
            "INSERT INTO required_human_setup_prs(product_id, pr_url, closed_unmerged) VALUES (?1, ?2, 1)
            ON CONFLICT(product_id, pr_url) DO UPDATE SET closed_unmerged = 1",
            params![product_id, pr],
        )?;
        let (id, created): (Option<String>, bool) = tx.query_row(
            "SELECT task_id, created_task FROM required_human_setup_prs WHERE product_id = ?1 AND pr_url = ?2",
            params![product_id, pr],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let Some(id) = id else {
            return Ok(());
        };
        let Some(task) = query_task(tx, &id)?.filter(|t| t.deleted_at.is_none() && !t.status.is_terminal()) else {
            return Ok(());
        };
        let patch = if created {
            // A shared task remains necessary for its other live PRs.
            let shared: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM required_human_setup_prs WHERE task_id = ?1 AND closed_unmerged = 0)",
                [&id],
                |r| r.get(0),
            )?;
            if shared {
                return Ok(());
            }
            WorkItemPatch {
                status: Some("archived".into()),
                archived_reason: Some(format!("Implementation PR closed without merging: {pr}")),
                ..Default::default()
            }
        } else {
            let description =
                boss_engine_proposal_validation::human_setup::without_task_section(&task.description, &pr);
            if description == task.description {
                return Ok(());
            }
            WorkItemPatch {
                description: Some(description),
                force_shrink: true,
                ..Default::default()
            }
        };
        self.update_task_in_tx(
            tx,
            pending,
            &task.id,
            patch,
            crate::task_status_audit::WriteAttribution {
                actor: "engine",
                provenance: Some("required_human_setup_pr_closed"),
            },
        )?;
        Ok(())
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// An open or merged observation of a PR previously seen closed: lift the
    /// closed marker and put its accepted gaps back for review, which restores
    /// the setup task or section and the work waiting on it. Setup a person
    /// already completed is not asked for again.
    pub fn reopen_required_human_setup_pr(&self, product_id: &str, pr: &str) -> Result<()> {
        let Some(pr) = boss_github::pr_url::canonical_pr_url(pr) else {
            return Ok(());
        };
        let mut conn = self.connect()?;
        // Read first: this runs for every observed PR and almost none match.
        let closed: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM required_human_setup_prs WHERE product_id = ?1 AND pr_url = ?2 AND closed_unmerged = 1)",
            params![product_id, pr],
            |r| r.get(0),
        )?;
        if !closed || !crate::human_setup::enabled(&conn)? {
            return Ok(());
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE required_human_setup_prs SET closed_unmerged = 0 WHERE product_id = ?1 AND pr_url = ?2",
            params![product_id, pr],
        )?;
        tx.execute(
            "UPDATE required_human_setup_reviews SET verdict = NULL, reason = ?3, event_id = NULL, attempts = 0, task_id = NULL
             WHERE verdict = 'accepted'
               AND gap_id IN (SELECT g.id FROM origin_gaps g JOIN tasks root ON root.id = g.chain_root_id
                              WHERE g.product_id = ?1 AND root.pr_url = ?2)
               AND NOT EXISTS (SELECT 1 FROM tasks t WHERE t.id = task_id AND t.status = 'done')",
            params![product_id, pr, crate::human_setup::REOPENED_REVIEW_REASON],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The end of a PR observed for a chain whose root is terminal or deleted,
    /// so the root's own merged or closed transition will not run.
    pub fn end_orphaned_required_human_setup_pr(&self, chain: &OrphanedRevisionChain, close: PrClose) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        match close {
            PrClose::ClosedUnmerged => self.close_human_setup_pr_in_tx(
                &tx,
                &mut pending,
                &chain.product_id,
                &chain.chain_root_id,
                &chain.pr_url,
            )?,
            // Nothing left to observe: stop watching.
            PrClose::Merged => {
                tx.execute(
                    "UPDATE required_human_setup_prs SET merged = 1 WHERE product_id = ?1 AND pr_url = ?2",
                    params![chain.product_id, chain.pr_url],
                )?;
            }
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }
}

/// PRs with an open setup task whose owning row is terminal or deleted, so no
/// status-keyed poller list observes them.
pub(crate) fn unwatched_setup_prs(conn: &Connection) -> Result<Vec<OrphanedRevisionChain>> {
    if !crate::human_setup::enabled(conn)? {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT DISTINCT root.id, p.product_id, p.pr_url FROM required_human_setup_prs p
         CROSS JOIN tasks t ON t.id = p.task_id
         CROSS JOIN tasks root ON root.pr_url = p.pr_url AND root.product_id = p.product_id
         WHERE p.closed_unmerged = 0 AND p.merged = 0
           AND t.deleted_at IS NULL AND t.status NOT IN ('done', 'archived')
           AND root.kind != 'revision'
           AND (root.deleted_at IS NOT NULL OR root.status IN ('done', 'archived'))
         ORDER BY root.id, p.pr_url",
    )?;
    stmt.query_map([], |r| {
        Ok(OrphanedRevisionChain {
            chain_root_id: r.get(0)?,
            product_id: r.get(1)?,
            pr_url: r.get(2)?,
        })
    })?
    .collect::<rusqlite::Result<Vec<_>>>()
    .map_err(Into::into)
}
