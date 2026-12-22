//! Durable, event-triggered split continuations. GitHub reads never hold a DB lock.

use super::*;

const PREFIX: &str = "split_prerequisite_request:";

pub(crate) fn request_key(id: &str) -> String {
    format!("{PREFIX}{id}")
}

pub(crate) fn enqueue(pending: &mut PendingEvents, conn: &Connection, task: &Task) -> Result<()> {
    conn.execute(
        "INSERT INTO metadata (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![request_key(&task.id), task.description],
    )?;
    pending.push(boss_event_bus::Event::DependencyPrereqsSatisfied {
        task_id: task.id.clone(),
    });
    Ok(())
}

impl WorkDb {
    /// Resolve one durable request outside the connection mutex, then recheck
    /// its snapshot and all scheduling preconditions in a short transaction.
    pub fn resume_split_prerequisite(&self, id: &str, checker: &dyn PrStateChecker) -> Result<()> {
        let snapshot = {
            let conn = self.connect()?;
            anyhow::ensure!(
                crate::split_prerequisite_resume::enabled(&conn)?,
                "split prerequisite continuation disabled"
            );
            let Some(description) = conn
                .query_row("SELECT value FROM metadata WHERE key = ?1", [request_key(id)], |row| {
                    row.get::<_, String>(0)
                })
                .optional()?
            else {
                return Ok(());
            };
            let Some(task) = query_task(&conn, id)? else {
                return Ok(());
            };
            let root = get_chain_root_task(&conn, id)?.unwrap_or(task);
            (description, root.pr_url)
        };
        let state = snapshot.1.as_deref().map(|url| checker.check(url)).transpose()?;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !crate::split_prerequisite_resume::enabled(&tx)? {
            anyhow::bail!("split prerequisite continuation disabled");
        }
        if let Some(task) = query_task(&tx, id)? {
            let root = get_chain_root_task(&tx, id)?.unwrap_or_else(|| task.clone());
            anyhow::ensure!(root.pr_url == snapshot.1, "split PR changed during lookup");
            if task.description == snapshot.0 {
                let mut pending = PendingEvents::new();
                crate::split_prerequisite_resume::resume(&mut pending, &tx, id, &now_string(), state)?;
                anyhow::ensure!(
                    query_task(&tx, id)?
                        .is_some_and(|task| task.description.contains("## Split prerequisite continuation")),
                    "split continuation is still gated or parked"
                );
                crate::dep_helpers::repair_stale_dependency_graph(&mut pending, &tx, id, &now_string())?;
                tx.execute("DELETE FROM metadata WHERE key = ?1", [request_key(id)])?;
                self.commit_pending(tx, pending)?;
                return Ok(());
            }
        }
        // Keep edits made while GitHub was being read: retry from the fresh
        // brief rather than dropping the promised continuation.
        if let Some(task) = query_task(&tx, id)? {
            if task.description.contains("## Over-limit change split automatically (")
                && !task.description.contains("## Split prerequisite continuation")
                && task.deleted_at.is_none()
            {
                tx.execute(
                    "UPDATE metadata SET value = ?2 WHERE key = ?1",
                    params![request_key(id), task.description],
                )?;
                tx.commit()?;
                anyhow::bail!("split brief changed during lookup");
            }
        }
        tx.execute("DELETE FROM metadata WHERE key = ?1", [request_key(id)])?;
        tx.commit()?;
        Ok(())
    }

    /// Subscribe before replaying unfinished requests at startup. Each failed
    /// request retries its own event; there is no periodic candidate sweep.
    pub fn spawn_split_prerequisite_resumer(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let db = Arc::clone(self);
        let mut events = db.event_bus().subscribe(boss_event_bus::TopicFilter::kind(
            boss_event_bus::EventKind::DependencyPrereqsSatisfied,
        ));
        tokio::spawn(async move {
            let replay = (|| -> Result<Vec<String>> {
                let conn = db.connect()?;
                let mut stmt = conn.prepare("SELECT key FROM metadata WHERE key GLOB ?1")?;
                Ok(stmt
                    .query_map([format!("{PREFIX}*")], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })();
            match replay {
                Ok(keys) => {
                    for key in keys {
                        db.event_bus()
                            .publish(boss_event_bus::Event::DependencyPrereqsSatisfied {
                                task_id: key[PREFIX.len()..].to_owned(),
                            });
                    }
                }
                Err(error) => tracing::error!(?error, "failed to replay split continuations"),
            }
            let mut active = std::collections::HashSet::new();
            let mut workers = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    Some(boss_event_bus::Event::DependencyPrereqsSatisfied { task_id }) = events.recv() => {
                        if !active.insert(task_id.clone()) { continue; }
                        let db = Arc::clone(&db);
                        workers.spawn(async move {
                            loop {
                                let db = Arc::clone(&db);
                                let id = task_id.clone();
                                match tokio::task::spawn_blocking(move || db.resume_split_prerequisite(&id, &GhPrStateChecker)).await {
                                    Ok(Ok(())) => return task_id,
                                    result => tracing::warn!(?result, %task_id, "split continuation event will retry"),
                                }
                                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                            }
                        });
                    }
                    Some(result) = workers.join_next() => {
                        if let Ok(id) = result { active.remove(&id); }
                    }
                    else => break,
                }
            }
        })
    }
}
