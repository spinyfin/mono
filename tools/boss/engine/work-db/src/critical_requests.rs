//! Pending human decisions, separate from attention items. A confirmation
//! consumes the request and records every priority write in one transaction.
use super::*;
use crate::schema_init::table_has_column;
use anyhow::ensure;

pub(crate) const SUGGESTION_MIGRATION_ID: &str = "20270102_0900_critical_request_suggestion";

/// `suggested` marks a request whose stored text is the coordinator's reason,
/// not the human's words.
pub(crate) fn migrate_suggestion(conn: &Connection) -> Result<()> {
    if !table_has_column(conn, "critical_requests", "suggested")? {
        conn.execute_batch("ALTER TABLE critical_requests ADD COLUMN suggested INTEGER NOT NULL DEFAULT 0;")?;
    }
    Ok(())
}

/// Why a confirmation is being asked for. It is shown to the human, who alone
/// can set `critical`.
#[derive(Debug, Clone, Copy)]
pub enum CriticalJustification<'a> {
    /// The human's own words asking for critical.
    HumanAsk(&'a str),
    /// The coordinator's description of the breakage it suggests this for.
    CoordinatorReason(&'a str),
}

fn insert_critical_request_in_tx(
    conn: &Connection,
    ids: &[String],
    why: CriticalJustification<'_>,
) -> Result<(String, String, bool)> {
    ensure!(!ids.is_empty() && ids.len() <= 50, "select between one and fifty items");
    let (text, suggested, missing) = match why {
        CriticalJustification::HumanAsk(ask) => (ask, false, "the human's verbatim ask"),
        CriticalJustification::CoordinatorReason(reason) => (reason, true, "a short reason"),
    };
    ensure!(
        !text.trim().is_empty() && text.len() <= 8000,
        "provide {missing} (at most 8000 bytes)"
    );
    let pending: i64 = conn.query_row(
        "SELECT COUNT(*) FROM critical_requests WHERE resolved_at IS NULL AND expires_at > unixepoch()",
        [],
        |row| row.get(0),
    )?;
    ensure!(pending < 5, "there are already five pending critical-priority requests");
    let mut items = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for id in ids {
        ensure!(seen.insert(id), "duplicate work item");
        let (name, priority): (String, String) = conn.query_row(
            "SELECT name, priority FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        items.push(serde_json::json!({"id": id, "name": name, "priority": priority}));
    }
    let id = next_id("critical_request");
    conn.execute(
        "INSERT INTO critical_requests (id, items, ask, suggested, expires_at)
         VALUES (?1, ?2, ?3, ?4, unixepoch() + 300)",
        params![id, serde_json::to_string(&items)?, text, suggested],
    )?;
    Ok((id, text.to_owned(), suggested))
}

impl WorkDb {
    pub fn request_critical(&self, ids: &[String], why: CriticalJustification<'_>) -> Result<String> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (id, _, _) = insert_critical_request_in_tx(&tx, ids, why)?;
        tx.commit()?;
        Ok(id)
    }

    /// A background coordinator request must belong to its evaluating event:
    /// the active-turn and event-kind rules match other background mutations,
    /// and the request commits together with its gatekeeper audit row.
    pub fn request_critical_for_event(
        &self,
        binding: &crate::gatekeeper_guard::GatekeeperBinding,
        ids: &[String],
        why: CriticalJustification<'_>,
    ) -> Result<String> {
        ensure!(
            matches!(why, CriticalJustification::CoordinatorReason(_)),
            "background critical-priority requests require a reason"
        );
        let target = ids.first().cloned().unwrap_or_default();
        self.gatekeeper_transaction(binding, |tx, _pending, event| {
            if event.trigger_kind.is_ci_judgement() {
                return Err(crate::gatekeeper_guard::refuse(
                    boss_protocol::GatekeeperRefusal::Scope,
                    "CI judgement events permit only the matching gatekeeper resolution.",
                ));
            }
            let (id, text, _suggested) = insert_critical_request_in_tx(tx, ids, why)?;
            let detail = serde_json::json!({
                "item_ids": ids,
                "reason": text,
            });
            Ok((
                id,
                boss_protocol::GatekeeperActionKind::RequestCriticalPriority,
                target.clone(),
                detail,
            ))
        })
    }

    pub fn list_critical_requests(&self) -> Result<Vec<serde_json::Value>> {
        let rows = self.query_vec(
            "SELECT id, items, ask, expires_at, suggested FROM critical_requests
             WHERE resolved_at IS NULL AND expires_at > unixepoch() ORDER BY expires_at, id",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, bool>(4)?,
                ))
            },
        )?;
        rows.into_iter().map(|(id, items, text, expires_at, suggested)| {
            // The key says whose words these are.
            let key = if suggested { "reason" } else { "ask" };
            Ok(serde_json::json!({"id": id, "items": serde_json::from_str::<serde_json::Value>(&items)?, key: text, "expires_at": expires_at}))
        }).collect()
    }

    /// The RPC handler must authenticate the exact app peer before calling.
    pub fn resolve_critical_request(&self, id: &str, confirm: bool) -> Result<Vec<String>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let items: String = tx.query_row(
            "SELECT items FROM critical_requests WHERE id = ?1 AND resolved_at IS NULL AND expires_at > unixepoch()",
            [id], |row| row.get(0),
        ).optional()?.context("critical-priority request is missing, expired, or already resolved")?;
        let items: Vec<serde_json::Value> = serde_json::from_str(&items)?;
        let now = now_string();
        let mut changed = Vec::new();
        if confirm {
            for item in items {
                let item_id = item["id"].as_str().context("invalid stored item")?;
                let expected = item["priority"].as_str().context("invalid stored priority")?;
                let priority: String = tx.query_row(
                    "SELECT priority FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
                    [item_id],
                    |row| row.get(0),
                )?;
                ensure!(
                    priority == expected,
                    "priority changed since the request; request confirmation again"
                );
                tx.execute(
                    "INSERT INTO critical_request_changes VALUES (?1, ?2, ?3)",
                    params![id, item_id, priority],
                )?;
                task_status_audit::execute(
                    &tx,
                    "critical_priority_confirmation",
                    "human",
                    "UPDATE tasks SET priority = 'critical', critical_set_by = 'human', critical_set_at = ?2, updated_at = ?2 WHERE id = ?1",
                    params![item_id, now],
                )?;
                changed.push(item_id.to_owned());
                let cascaded = crate::chain_helpers::cascade_priority_to_open_revisions(
                    &tx,
                    item_id,
                    crate::critical_priority::PRIORITY_CRITICAL,
                    Some("human"),
                    Some(&now),
                    &now,
                )?;
                changed.extend(cascaded);
            }
        }
        tx.execute(
            "UPDATE critical_requests SET resolved_at = ?2, confirmed_by = ?3 WHERE id = ?1",
            params![id, now, confirm.then_some("human")],
        )?;
        tx.commit()?;
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::create_test_product;

    fn fixture() -> (tempfile::TempDir, WorkDb, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
        let product = create_test_product(&db);
        let ids = (0..2)
            .map(|i| {
                db.create_chore(
                    boss_protocol::CreateChoreInput::builder()
                        .product_id(product.id.clone())
                        .name(format!("item {i}"))
                        .build(),
                )
                .unwrap()
                .id
            })
            .collect();
        (dir, db, ids)
    }

    #[test]
    fn confirmation_is_atomic_consumed_and_preserves_verbatim_authorization() {
        let (_dir, db, ids) = fixture();
        let ask = "Please set both selected items to critical.\nThanks.";
        let id = db.request_critical(&ids, CriticalJustification::HumanAsk(ask)).unwrap();
        assert_eq!(db.list_critical_requests().unwrap()[0]["ask"], ask);
        assert_eq!(db.resolve_critical_request(&id, true).unwrap(), ids);
        assert!(db.list_critical_requests().unwrap().is_empty());
        assert!(db.resolve_critical_request(&id, true).is_err());
        let conn = db.connect().unwrap();
        for item in ids {
            let (priority, who, when, quote): (String, String, String, String) = conn
                .query_row(
                    "SELECT t.priority, r.confirmed_by, r.resolved_at, r.ask FROM tasks t
                 JOIN critical_request_changes c ON c.work_item_id = t.id
                 JOIN critical_requests r ON r.id = c.request_id WHERE t.id = ?1",
                    [item],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap();
            assert_eq!(priority, "critical");
            assert_eq!(who, "human");
            assert!(!when.is_empty());
            assert_eq!(quote, ask);
        }
    }

    #[test]
    fn forged_expired_and_denied_requests_cannot_change_priority() {
        let (_dir, db, ids) = fixture();
        assert!(db.resolve_critical_request("forged", true).is_err());
        let expired = db
            .request_critical(&ids, CriticalJustification::HumanAsk("set both critical"))
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE critical_requests SET expires_at = unixepoch() WHERE id = ?1",
                [&expired],
            )
            .unwrap();
        assert!(db.resolve_critical_request(&expired, true).is_err());
        let denied = db
            .request_critical(&ids, CriticalJustification::HumanAsk("set both critical"))
            .unwrap();
        assert!(db.resolve_critical_request(&denied, false).unwrap().is_empty());
        assert!(db.resolve_critical_request(&denied, true).is_err());
        for id in ids {
            let priority: String = db
                .connect()
                .unwrap()
                .query_row("SELECT priority FROM tasks WHERE id = ?1", [id], |row| row.get(0))
                .unwrap();
            assert_eq!(priority, "medium");
        }
    }

    #[test]
    fn changed_item_rolls_back_entire_batch_and_lowering_remains_allowed() {
        let (_dir, db, ids) = fixture();
        let id = db
            .request_critical(&ids, CriticalJustification::HumanAsk("both critical"))
            .unwrap();
        db.update_work_item(
            &ids[1],
            WorkItemPatch {
                priority: Some("high".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(db.resolve_critical_request(&id, true).is_err());
        let count: i64 = db
            .connect()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM tasks WHERE priority = 'critical'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
        let fresh = db
            .request_critical(&ids, CriticalJustification::HumanAsk("both critical"))
            .unwrap();
        db.resolve_critical_request(&fresh, true).unwrap();
        for id in ids {
            db.update_work_item_as_actor(
                &id,
                WorkItemPatch {
                    priority: Some("high".into()),
                    ..Default::default()
                },
                "boss",
            )
            .unwrap();
        }
    }

    #[test]
    fn confirm_critical_request_cascades_to_open_revisions() {
        let (_dir, db, ids) = fixture();
        let parent_id = &ids[0];
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/999' WHERE id = ?1",
                [parent_id],
            )
            .unwrap();
        let checker = crate::FakePrStateChecker::always(crate::PrOpenState::Open);
        let open_rev = db
            .create_revision(
                boss_protocol::CreateRevisionInput::builder()
                    .parent_task_id(parent_id)
                    .description("Open revision")
                    .build(),
                &checker,
            )
            .unwrap();
        let done_rev = db
            .create_revision(
                boss_protocol::CreateRevisionInput::builder()
                    .parent_task_id(parent_id)
                    .description("Done revision")
                    .build(),
                &checker,
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&done_rev.id])
            .unwrap();

        let req_id = db
            .request_critical(
                std::slice::from_ref(parent_id),
                CriticalJustification::HumanAsk("ship now"),
            )
            .unwrap();
        let changed = db.resolve_critical_request(&req_id, true).unwrap();
        assert!(changed.contains(parent_id));
        assert!(changed.contains(&open_rev.id));
        assert!(!changed.contains(&done_rev.id));

        let open_after = crate::query_ensure::query_task(&db.connect().unwrap(), &open_rev.id)
            .unwrap()
            .unwrap();
        assert_eq!(open_after.priority, "critical");
        assert_eq!(open_after.critical_set_by.as_deref(), Some("human"));
        assert!(open_after.critical_set_at.is_some());

        let done_after = crate::query_ensure::query_task(&db.connect().unwrap(), &done_rev.id)
            .unwrap()
            .unwrap();
        assert_eq!(done_after.priority, "medium");
    }

    #[test]
    fn coordinator_reason_is_a_suggestion_that_changes_nothing_until_confirmed() {
        let (_dir, db, ids) = fixture();
        let id = &ids[0];
        db.update_work_item(
            id,
            WorkItemPatch {
                priority: Some("high".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let priority = || -> String {
            db.connect()
                .unwrap()
                .query_row("SELECT priority FROM tasks WHERE id = ?1", [id], |row| row.get(0))
                .unwrap()
        };
        let why = CriticalJustification::CoordinatorReason("main has been failing since 09:00");
        let request = db.request_critical(std::slice::from_ref(id), why).unwrap();
        let listed = db.list_critical_requests().unwrap();
        assert_eq!(listed[0]["reason"], "main has been failing since 09:00");
        assert!(
            listed[0].get("ask").is_none(),
            "a reason must not pose as the human's ask"
        );
        assert_eq!(priority(), "high");

        assert!(db.resolve_critical_request(&request, false).unwrap().is_empty());
        assert_eq!(priority(), "high");

        let request = db.request_critical(std::slice::from_ref(id), why).unwrap();
        db.resolve_critical_request(&request, true).unwrap();
        assert_eq!(priority(), "critical");
    }
}
