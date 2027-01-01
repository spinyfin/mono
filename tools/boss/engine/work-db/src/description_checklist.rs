//! Ticking one task-list item in a task's description.
//!
//! The description is the only record of the tick. This write is deliberately
//! not an ordinary brief edit: it does not go through `update_task_in_tx`, so it
//! never resumes, re-dispatches or otherwise reacts to a changed brief.

use crate::*;

#[work_db_boundary::instrument]
impl WorkDb {
    /// Set the item that `seen_description` has on `line` to `checked`. See
    /// [`boss_task_checklist::set_checked`] for how the item is found in a
    /// description that has changed since. A refusal writes nothing and is
    /// returned as the error's [`boss_task_checklist::Refusal`].
    ///
    /// Returns false when the item was already in the wanted state.
    pub fn set_description_checklist_item(
        &self,
        id: &str,
        line: u32,
        checked: bool,
        seen_description: &str,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        // Immediate: the description must not change between read and write.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = query_task(&tx, id)?
            .filter(|task| task.deleted_at.is_none())
            .with_context(|| format!("unknown task: {id}"))?;
        let Some(description) = boss_task_checklist::set_checked(&task.description, seen_description, line, checked)?
        else {
            return Ok(false);
        };
        let updated_at = now_string();
        let before_sha = crate::gatekeeper::task_description_sha256(&task.description);
        let after_sha = crate::gatekeeper::task_description_sha256(&description);
        tx.execute(
            "UPDATE tasks SET description = ?2, updated_at = ?3 WHERE id = ?1",
            params![task.id, description, updated_at],
        )?;
        // A checklist tick is not an edit of the brief, so active gatekeeper
        // events whose snapshot still matched before the tick stay valid.
        // Already-stale events keep their old hash and remain stale.
        tx.execute(
            "UPDATE gatekeeper_events
             SET task_description_sha256 = ?3, task_snapshot_updated_at = ?4
             WHERE work_item_id = ?1
               AND state IN ('queued', 'evaluating')
               AND task_description_sha256 = ?2",
            params![task.id, before_sha, after_sha, updated_at],
        )?;
        let mut pending = PendingEvents::new();
        stage_task_board_change(&mut pending, &tx, &task.id)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gatekeeper::task_description_sha256;
    use crate::gatekeeper_guard::{GatekeeperBinding, GatekeeperError};
    use boss_protocol::{GatekeeperActionKind, GatekeeperRefusal};

    fn seed_event(db: &WorkDb, task: &Task, event_id: &str, desc_sha: &str, state: &str, spawn_token: &str) {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO gatekeeper_events (
                id, work_item_id, product_id, execution_id, trigger_kind,
                original_payload_json, task_snapshot_updated_at, task_description_sha256,
                state, coordinator_spawn_token, created_at
             ) VALUES (?1, ?2, ?3, 'exec_1', 'operator_question', '{}', ?4, ?5, ?6, ?7, ?8)",
            params![
                event_id,
                task.id,
                task.product_id,
                task.updated_at,
                desc_sha,
                state,
                spawn_token,
                now_string(),
            ],
        )
        .unwrap();
    }

    fn make_chore(db: &WorkDb, product_id: &str, name: &str, description: &str) -> Task {
        db.create_chore(
            CreateChoreInput::builder()
                .product_id(product_id)
                .name(name)
                .description(description)
                .human_driven(true)
                .build(),
        )
        .unwrap()
    }

    #[test]
    fn tick_carries_gatekeeper_hash_forward_while_ordinary_edit_supersedes() {
        let (_dir, db) = crate::test_support::open_db();
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("P")
                    .repo_remote_url("git@github.com:spinyfin/mono.git")
                    .build(),
            )
            .unwrap();
        let initial = "- [ ] one\n- [ ] two";
        let task = make_chore(&db, &product.id, "Checklist chore", initial);

        seed_event(
            &db,
            &task,
            "gk_tick",
            &task_description_sha256(initial),
            "evaluating",
            "tok_1",
        );
        let binding = GatekeeperBinding {
            event_id: "gk_tick".to_owned(),
            spawn_token: "tok_1".to_owned(),
        };

        assert!(db.set_description_checklist_item(&task.id, 1, true, initial).unwrap());
        let after_tick = query_task(&db.connect().unwrap(), &task.id).unwrap().unwrap();
        let event = db.get_gatekeeper_event("gk_tick").unwrap().unwrap();
        assert_eq!(
            event.task_description_sha256,
            task_description_sha256(&after_tick.description)
        );
        assert_eq!(event.task_snapshot_updated_at, after_tick.updated_at);

        let applied = db.gatekeeper_transaction(&binding, |_tx, _pending, _event| {
            Ok((
                "ok",
                GatekeeperActionKind::WriteNotes,
                task.id.clone(),
                serde_json::json!({}),
            ))
        });
        assert_eq!(applied.unwrap(), "ok");

        // An already-stale event must keep its old hash after a tick.
        let task2 = make_chore(&db, &product.id, "Stale chore", initial);
        seed_event(&db, &task2, "gk_stale", "stale-sha", "queued", "tok_2");
        assert!(db.set_description_checklist_item(&task2.id, 1, true, initial).unwrap());
        let stale_event = db.get_gatekeeper_event("gk_stale").unwrap().unwrap();
        assert_eq!(stale_event.task_description_sha256, "stale-sha");

        // Control: an ordinary description edit supersedes the gatekeeper event.
        let task3 = make_chore(&db, &product.id, "Edited chore", initial);
        seed_event(
            &db,
            &task3,
            "gk_edit",
            &task_description_sha256(initial),
            "evaluating",
            "tok_3",
        );
        db.update_task(
            &task3.id,
            WorkItemPatch::builder()
                .description("Completely rewritten brief")
                .build(),
            "human",
        )
        .unwrap();
        let edit_binding = GatekeeperBinding {
            event_id: "gk_edit".to_owned(),
            spawn_token: "tok_3".to_owned(),
        };
        let err = db
            .gatekeeper_transaction(&edit_binding, |_tx, _pending, _event| {
                Ok((
                    "should_not_run",
                    GatekeeperActionKind::WriteNotes,
                    task3.id.clone(),
                    serde_json::json!({}),
                ))
            })
            .unwrap_err();
        let refusal = err.downcast_ref::<GatekeeperError>().expect("expected GatekeeperError");
        assert_eq!(refusal.reason, GatekeeperRefusal::SupersededByOperator);
    }
}
