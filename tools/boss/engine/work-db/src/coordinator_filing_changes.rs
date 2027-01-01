//! Changed filing inputs for indexed coordinator reconciliation.
use crate::{Connection, Result};

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    let flag = boss_feature_flags::COORDINATOR_INDEXED_SETTLE_FLAG;
    let enabled =
        format!("COALESCE((SELECT trim(value) FROM metadata WHERE key='{flag}'),'true') NOT IN ('false','0','off')");
    // An enclosing UPSERT can override OR IGNORE inside triggers. Avoid the conflict before inserting.
    conn.execute_batch(&format!(
        "CREATE TABLE coordinator_thread_filing_changes (
             thread_id TEXT PRIMARY KEY NOT NULL REFERENCES coordinator_threads(id) ON DELETE CASCADE
         );
         INSERT INTO coordinator_thread_filing_changes SELECT id FROM coordinator_threads WHERE creation_trigger!='manual';
         CREATE TRIGGER coordinator_filing_item_insert AFTER INSERT ON coordinator_thread_items WHEN {enabled} BEGIN
             INSERT INTO coordinator_thread_filing_changes SELECT NEW.thread_id
                 WHERE NOT EXISTS(SELECT 1 FROM coordinator_thread_filing_changes WHERE thread_id=NEW.thread_id);
         END;
         CREATE TRIGGER coordinator_filing_item_delete AFTER DELETE ON coordinator_thread_items WHEN {enabled} BEGIN
             INSERT INTO coordinator_thread_filing_changes SELECT OLD.thread_id
                 WHERE EXISTS(SELECT 1 FROM coordinator_threads WHERE id=OLD.thread_id)
                   AND NOT EXISTS(SELECT 1 FROM coordinator_thread_filing_changes WHERE thread_id=OLD.thread_id);
         END;
         CREATE TRIGGER coordinator_filing_item_update AFTER UPDATE OF thread_id,turn_uid,tag_source ON coordinator_thread_items
         WHEN (OLD.thread_id IS NOT NEW.thread_id OR OLD.turn_uid IS NOT NEW.turn_uid OR OLD.tag_source IS NOT NEW.tag_source) AND {enabled} BEGIN
             INSERT INTO coordinator_thread_filing_changes SELECT OLD.thread_id
                 WHERE NOT EXISTS(SELECT 1 FROM coordinator_thread_filing_changes WHERE thread_id=OLD.thread_id);
             INSERT INTO coordinator_thread_filing_changes SELECT NEW.thread_id
                 WHERE NOT EXISTS(SELECT 1 FROM coordinator_thread_filing_changes WHERE thread_id=NEW.thread_id);
         END;
         CREATE TRIGGER coordinator_filing_turn_update
         AFTER UPDATE OF latent_work_items_json, started_at ON coordinator_history_turns
         WHEN (OLD.latent_work_items_json IS NOT NEW.latent_work_items_json OR OLD.started_at IS NOT NEW.started_at) AND {enabled} BEGIN
             INSERT INTO coordinator_thread_filing_changes
                 SELECT DISTINCT i.thread_id FROM coordinator_thread_items i WHERE i.turn_uid=NEW.turn_uid
                   AND NOT EXISTS(SELECT 1 FROM coordinator_thread_filing_changes c WHERE c.thread_id=i.thread_id);
         END;
         CREATE TRIGGER coordinator_filing_thread_update
         AFTER UPDATE OF creation_trigger,status ON coordinator_threads
         WHEN (OLD.creation_trigger IS NOT NEW.creation_trigger OR OLD.status IS NOT NEW.status) AND {enabled} BEGIN
             INSERT INTO coordinator_thread_filing_changes SELECT NEW.id
                 WHERE NOT EXISTS(SELECT 1 FROM coordinator_thread_filing_changes WHERE thread_id=NEW.id);
         END;
         CREATE TRIGGER coordinator_filing_reenabled AFTER UPDATE OF value ON metadata
         WHEN NEW.key='{flag}' AND trim(OLD.value) IN ('false','0','off') AND trim(NEW.value) NOT IN ('false','0','off') BEGIN
             INSERT INTO coordinator_thread_filing_changes SELECT t.id FROM coordinator_threads t WHERE t.creation_trigger!='manual'
                 AND NOT EXISTS(SELECT 1 FROM coordinator_thread_filing_changes c WHERE c.thread_id=t.id);
         END;
         CREATE TRIGGER coordinator_filing_default_restored AFTER DELETE ON metadata
         WHEN OLD.key='{flag}' AND trim(OLD.value) IN ('false','0','off') BEGIN
             INSERT INTO coordinator_thread_filing_changes SELECT t.id FROM coordinator_threads t WHERE t.creation_trigger!='manual'
                 AND NOT EXISTS(SELECT 1 FROM coordinator_thread_filing_changes c WHERE c.thread_id=t.id);
         END;",
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    fn closed_filing_fixture() -> (tempfile::TempDir, crate::WorkDb) {
        let (dir, db) = crate::test_support::open_db();
        let product = db
            .create_product(crate::CreateProductInput::builder().name("Filings").build())
            .unwrap();
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO coordinator_threads(id,primary_product_id,product_source,title,title_source,status,creation_trigger,created_at,updated_at,last_activity_at)
             VALUES ('closed',?1,'explicit','Closed discussion','manual','resolved','work_item',1,1,1)",
            [product.id],
        ).unwrap();
        conn.execute_batch(
            "INSERT INTO coordinator_history_sessions(session_id,source_key,source_kind,driver,started_at)
             VALUES ('session','session','chat_generation','claude',1);
             INSERT INTO coordinator_history_turns(turn_uid,session_id,turn_seq,product_source,started_at,ended_at,latent_work_items_json)
             VALUES ('turn','session',1,'unscoped',10,11,'[\"work\"]');
",
        ).unwrap();
        let item = boss_protocol::CoordinatorChatItem {
            id: "item".to_owned(),
            seq: 1,
            updated_seq: 1,
            ts_ms: 10,
            kind: boss_protocol::CoordinatorChatItemKind::Message(
                boss_protocol::CoordinatorChatMessageItem::builder()
                    .role(boss_protocol::CoordinatorChatMessageRole::Operator)
                    .text("Filed work.")
                    .build(),
            ),
        };
        conn.execute(
            "INSERT INTO coordinator_history_items(item_uid,session_id,turn_uid,item_id,item_seq,created_at,item_kind,item_json)
             VALUES ('item','session','turn','item',1,10,'message',?1)",
            [serde_json::to_string(&item).unwrap()],
        ).unwrap();
        conn.execute(
            "INSERT INTO coordinator_thread_items(thread_id,item_uid,turn_uid,tag_source,created_at)
             VALUES ('closed','item','turn','coordinator',10)",
            [],
        )
        .unwrap();
        drop(conn);
        (dir, db)
    }

    #[test]
    fn settle_observes_new_filings_on_closed_threads_without_revisiting_history() {
        let (_dir, db) = closed_filing_fixture();
        assert!(db.settle_coordinator_threads(100).unwrap().is_empty());
        let conn = db.connect().unwrap();
        let settled = || {
            conn.query_row(
                "SELECT settled_filed_at FROM coordinator_thread_requests WHERE thread_id='closed'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
        };
        assert_eq!(settled(), 10);
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM coordinator_thread_filing_changes", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        conn.execute("UPDATE coordinator_history_turns SET started_at=started_at, latent_work_items_json=latent_work_items_json WHERE turn_uid='turn'", []).unwrap();
        conn.execute(
            "UPDATE coordinator_thread_items SET tag_source=tag_source WHERE item_uid='item'",
            [],
        )
        .unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM coordinator_thread_filing_changes", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        conn.execute(
            "UPDATE coordinator_history_turns SET started_at=20 WHERE turn_uid='turn'",
            [],
        )
        .unwrap();
        // The emergency switch must restore the historical query even if the change queue is incomplete.
        conn.execute("DELETE FROM coordinator_thread_filing_changes", [])
            .unwrap();
        drop(conn);
        db.set_metadata(boss_feature_flags::COORDINATOR_INDEXED_SETTLE_FLAG, "false")
            .unwrap();
        assert!(db.settle_coordinator_threads(200).unwrap().is_empty());
        let conn = db.connect().unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT settled_filed_at FROM coordinator_thread_requests WHERE thread_id='closed'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            20
        );
        conn.execute(
            "UPDATE coordinator_history_turns SET started_at=30 WHERE turn_uid='turn'",
            [],
        )
        .unwrap();
        drop(conn);
        db.set_metadata(boss_feature_flags::COORDINATOR_INDEXED_SETTLE_FLAG, "true")
            .unwrap();
        assert!(db.settle_coordinator_threads(300).unwrap().is_empty());
        let conn = db.connect().unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT settled_filed_at FROM coordinator_thread_requests WHERE thread_id='closed'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            30
        );
        // The role index must preserve storage's tolerance for malformed historical payloads.
        conn.execute(
            "UPDATE coordinator_history_items SET item_json='not json' WHERE item_uid='item'",
            [],
        )
        .unwrap();
        // Cascading thread deletion must not leave a queue entry or violate its foreign key.
        conn.execute("DELETE FROM coordinator_threads WHERE id='closed'", [])
            .unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM coordinator_thread_filing_changes", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn closing_an_unfinished_thread_acknowledges_its_filing_before_reopening() {
        let (_dir, db) = closed_filing_fixture();
        db.settle_coordinator_threads(100).unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute("UPDATE coordinator_threads SET status='active' WHERE id='closed'", [])
                .unwrap();
            conn.execute(
                "UPDATE coordinator_history_turns SET started_at=20 WHERE turn_uid='turn'",
                [],
            )
            .unwrap();
        }
        db.record_coordinator_thread_agent_launch(&["closed".to_owned()], 25)
            .unwrap();
        assert!(db.settle_coordinator_threads(200).unwrap().is_empty());
        db.set_coordinator_thread_closed("closed", true, 210).unwrap();
        assert!(db.settle_coordinator_threads(220).unwrap().is_empty());
        {
            let conn = db.connect().unwrap();
            assert_eq!(
                conn.query_row(
                    "SELECT settled_filed_at FROM coordinator_thread_requests WHERE thread_id='closed'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                20
            );
            conn.execute(
                "UPDATE coordinator_thread_requests SET agent_reported_at=agent_at WHERE thread_id='closed'",
                [],
            )
            .unwrap();
        }
        db.set_coordinator_thread_closed("closed", false, 230).unwrap();
        assert!(db.settle_coordinator_threads(240).unwrap().is_empty());
        assert_eq!(
            db.get_coordinator_thread("closed").unwrap().unwrap().status,
            boss_protocol::CoordinatorThreadStatus::Active
        );
    }

    #[test]
    fn existing_queue_entry_survives_an_outer_thread_upsert() {
        let (_dir, db) = closed_filing_fixture();
        let mut thread = db.get_coordinator_thread("closed").unwrap().unwrap();
        thread.status = boss_protocol::CoordinatorThreadStatus::Active;
        db.save_coordinator_thread(&thread).unwrap();
        assert_eq!(
            db.get_coordinator_thread("closed").unwrap().unwrap().status,
            boss_protocol::CoordinatorThreadStatus::Active
        );
        let conn = db.connect().unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM coordinator_thread_filing_changes WHERE thread_id='closed'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }
}
