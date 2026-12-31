//! Indexes for repeated timer- and event-driven queries.
//!
//! Covers:
//! - Follow-up backlog scan (`gatekeeper.rs`): `enqueue_pending_followup_batches`
//!   and `count_followup_events_resolved_since`.
//! - Host-timing start-boundary check (`host_timing.rs`):
//!   `live_execution_ids_missing_start_samples`.
//! - Coordinator thread agent evidence and work-change lookups
//!   (`coordinator_thread_agents.rs`, `coordinator_thread_reconciliation.rs`).
use super::{Connection, Result};

pub(super) const MIGRATION_ID: &str = "20261231_2152_repeated_query_indexes";

pub(super) const INDEXES_SQL: &str = "
    CREATE INDEX IF NOT EXISTS gatekeeper_followup_proposals_by_item_idx
        ON gatekeeper_events(work_item_id)
        WHERE trigger_kind = 'followup_proposals';
    CREATE INDEX IF NOT EXISTS gatekeeper_followup_proposals_resolved_at_idx
        ON gatekeeper_events(CAST(resolved_at AS INTEGER))
        WHERE trigger_kind = 'followup_proposals' AND state = 'resolved';
    CREATE INDEX IF NOT EXISTS attention_groups_open_followup_idx
        ON attention_groups(CAST(created_at AS INTEGER), id)
        WHERE kind = 'followup' AND state IN ('open', 'partially_answered');
    CREATE INDEX IF NOT EXISTS host_clock_samples_execution_session_trigger_idx
        ON host_clock_samples(execution_id, session_id, trigger)
        WHERE execution_id IS NOT NULL;
    CREATE INDEX IF NOT EXISTS coordinator_history_items_agent_session_idx
        ON coordinator_history_items(session_id, json_extract(item_json, '$.kind.session_id'))
        WHERE item_kind = 'agent';
    CREATE INDEX IF NOT EXISTS idx_coord_thread_links_target_id
        ON coordinator_thread_links(target_id);";

const ANALYZE_SQL: &str = "
    ANALYZE gatekeeper_followup_proposals_by_item_idx;
    ANALYZE gatekeeper_followup_proposals_resolved_at_idx;
    ANALYZE attention_groups_open_followup_idx;
    ANALYZE host_clock_samples_execution_session_trigger_idx;
    ANALYZE coordinator_history_items_agent_session_idx;
    ANALYZE idx_coord_thread_links_target_id;";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    crate::recurring_read_indexes::apply_with_stat1_guard(conn, INDEXES_SQL, ANALYZE_SQL)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXPECTED_INDEXES: &[&str] = &[
        "gatekeeper_followup_proposals_by_item_idx",
        "gatekeeper_followup_proposals_resolved_at_idx",
        "attention_groups_open_followup_idx",
        "host_clock_samples_execution_session_trigger_idx",
        "coordinator_history_items_agent_session_idx",
        "idx_coord_thread_links_target_id",
    ];

    fn existing_indexes(conn: &Connection) -> Vec<String> {
        conn.prepare(
            "SELECT name FROM sqlite_master
             WHERE type = 'index' AND name IN (
                 'gatekeeper_followup_proposals_by_item_idx',
                 'gatekeeper_followup_proposals_resolved_at_idx',
                 'attention_groups_open_followup_idx',
                 'host_clock_samples_execution_session_trigger_idx',
                 'coordinator_history_items_agent_session_idx',
                 'idx_coord_thread_links_target_id'
             )
             ORDER BY name",
        )
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    }

    #[test]
    fn upgrade_recreates_repeated_query_indexes_and_records_migration() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            let mut expected = EXPECTED_INDEXES.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
            expected.sort();
            assert_eq!(existing_indexes(&conn), expected);
            for index in EXPECTED_INDEXES {
                conn.execute_batch(&format!("DROP INDEX {index}")).unwrap();
            }
            conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [MIGRATION_ID])
                .unwrap();
            assert!(existing_indexes(&conn).is_empty());
        }
        drop(db);

        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
        let mut expected = EXPECTED_INDEXES.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        expected.sort();
        assert_eq!(existing_indexes(&conn), expected);
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = ?1",
                [MIGRATION_ID],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
        drop(dir);
    }

    #[test]
    fn repeated_query_plans_use_new_indexes_and_avoid_unbounded_scans() {
        let (dir, db) = crate::test_support::open_db();
        let conn = db.connect().unwrap();
        let plan_of = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> Vec<String> {
            conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(params, |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };

        let followup_groups_plan = plan_of(
            "SELECT g.id, COALESCE(g.association_task_id, g.source_task_id)
             FROM attention_groups g
             WHERE g.kind = 'followup'
               AND g.state IN ('open', 'partially_answered')
               AND EXISTS (
                   SELECT 1 FROM attentions a
                   WHERE a.group_id = g.id AND a.answer_state = 'open'
               )
             ORDER BY CAST(g.created_at AS INTEGER) ASC, g.id ASC",
            &[],
        );
        assert!(
            followup_groups_plan
                .iter()
                .any(|step| step.contains("attention_groups_open_followup_idx")),
            "{followup_groups_plan:#?}"
        );

        let followup_prior_plan = plan_of(
            "SELECT original_payload_json FROM gatekeeper_events INDEXED BY gatekeeper_followup_proposals_by_item_idx
             WHERE work_item_id = ?1
               AND trigger_kind = 'followup_proposals'
               AND COALESCE(disposition, '') != 'superseded_by_newer_event'",
            &[&"task_1"],
        );
        assert!(
            followup_prior_plan
                .iter()
                .any(|step| step
                    .contains("SEARCH gatekeeper_events USING INDEX gatekeeper_followup_proposals_by_item_idx")),
            "{followup_prior_plan:#?}"
        );

        let followup_resolved_plan = plan_of(
            "SELECT COUNT(*) FROM gatekeeper_events
             WHERE trigger_kind = 'followup_proposals'
               AND state = 'resolved'
               AND CAST(resolved_at AS INTEGER) >= ?1",
            &[&0i64],
        );
        assert!(
            followup_resolved_plan
                .iter()
                .any(|step| step.contains("gatekeeper_followup_proposals_resolved_at_idx")),
            "{followup_resolved_plan:#?}"
        );

        let host_timing_plan = plan_of(
            "SELECT we.id FROM work_executions we INDEXED BY work_executions_ready_idx
             WHERE COALESCE(we.host_id, 'local') = ?1
               AND we.status IN ('running', 'waiting_human')
               AND NOT EXISTS (
                   SELECT 1 FROM host_clock_samples s INDEXED BY host_clock_samples_execution_session_trigger_idx
                    WHERE s.execution_id IS NOT NULL
                      AND s.execution_id = we.id
                      AND s.session_id = ?2
                      AND s.trigger IN ('execution_start', 'execution_recovery', 'execution_uncertain')
               )
             ORDER BY we.started_at ASC, we.id ASC",
            &[&"local", &"sess_1"],
        );
        assert!(
            host_timing_plan
                .iter()
                .any(|step| step.contains("SEARCH we USING INDEX work_executions_ready_idx")),
            "{host_timing_plan:#?}"
        );
        assert!(
            host_timing_plan.iter().any(|step| {
                step.contains("SEARCH s USING COVERING INDEX host_clock_samples_execution_session_trigger_idx")
            }),
            "{host_timing_plan:#?}"
        );

        let coord_agent_ids_plan = plan_of(
            "SELECT DISTINCT t.id FROM coordinator_threads t
             JOIN coordinator_thread_links l ON l.thread_id = t.id
             WHERE t.status = 'active' AND l.target_kind = 'subagent'
               AND l.target_id >= ?1 AND l.target_id < ?2
             ORDER BY t.id",
            &[&"gen1:", &"gen1;"],
        );
        assert!(
            coord_agent_ids_plan.iter().any(|step| step
                .contains("idx_coord_thread_links_by_target (target_kind=? AND target_id>? AND target_id<?)")),
            "{coord_agent_ids_plan:#?}"
        );

        let coord_agent_items_plan = plan_of(
            "SELECT i.item_json FROM coordinator_history_items i INDEXED BY coordinator_history_items_agent_session_idx
             WHERE i.session_id = ?1
               AND i.item_kind = 'agent'
               AND json_extract(i.item_json, '$.kind.session_id') = ?2
             ORDER BY i.item_seq",
            &[&"sess_1", &"child_1"],
        );
        assert!(
            coord_agent_items_plan
                .iter()
                .any(|step| step.contains("SEARCH i USING INDEX coordinator_history_items_agent_session_idx")),
            "{coord_agent_items_plan:#?}"
        );

        let coord_work_needed_plan = plan_of(
            "SELECT EXISTS(SELECT 1 FROM coordinator_thread_links WHERE target_id IN (SELECT value FROM json_each(?1)))",
            &[&"[\"task_1\"]"],
        );
        assert!(
            coord_work_needed_plan.iter().any(|step| step
                .contains("SEARCH coordinator_thread_links USING COVERING INDEX idx_coord_thread_links_target_id")),
            "{coord_work_needed_plan:#?}"
        );

        drop(dir);
    }

    #[test]
    fn coordinator_thread_agent_evidence_matches_colon_generations_and_latest_updated_seq() {
        use boss_protocol::{
            CoordinatorChatAgentItem, CoordinatorChatAgentStatus, CoordinatorChatItem, CoordinatorChatItemKind,
            CoordinatorThreadCreationTrigger, CoordinatorThreadLink, CoordinatorThreadLinkKind,
            CoordinatorThreadSummary,
        };
        let (dir, db) = crate::test_support::open_db();
        let product = db
            .create_product(crate::CreateProductInput::builder().name("Alpha").build())
            .unwrap();
        let make_item = |id: &str, seq: i64, updated_seq: u64, child: &str, status: CoordinatorChatAgentStatus| {
            let item = CoordinatorChatItem {
                id: id.to_owned(),
                seq: seq as u64,
                updated_seq,
                ts_ms: 100 + seq as u64,
                kind: CoordinatorChatItemKind::Agent(
                    CoordinatorChatAgentItem::builder()
                        .session_id(child)
                        .name("worker")
                        .status(status)
                        .build(),
                ),
            };
            crate::CoordinatorHistoryItemInput::builder()
                .item_uid(format!("uid:{id}:{seq}"))
                .item_id(id)
                .item_seq(seq)
                .created_at_ms(100 + seq)
                .item_kind("agent")
                .item_json(serde_json::to_string(&item).unwrap())
                .searchable_text("worker")
                .build()
        };
        db.persist_coordinator_history_session(
            &crate::CoordinatorHistorySessionInput::builder()
                .session_id("gen:colon")
                .source_key("gen:colon")
                .source_kind("chat_generation")
                .generation_id("gen:colon")
                .driver("claude")
                .started_at_ms(100)
                .build(),
            &[crate::CoordinatorHistoryTurnInput::builder()
                .turn_uid("gen:colon:turn:1")
                .turn_seq(1)
                .product_source("unscoped")
                .started_at_ms(100)
                .ended_at_ms(110)
                .items(vec![
                    make_item("a1", 1, 10, "child-1", CoordinatorChatAgentStatus::Running),
                    make_item("a1", 2, 20, "child-1", CoordinatorChatAgentStatus::Completed),
                    make_item("a1", 3, 15, "child-1", CoordinatorChatAgentStatus::Failed),
                    make_item("a2", 4, 5, "child-2", CoordinatorChatAgentStatus::Running),
                ])
                .build()],
        )
        .unwrap();
        let thread = CoordinatorThreadSummary::builder()
            .id("thr_agent")
            .primary_product_id(&product.id)
            .title("Agent thread")
            .creation_trigger(CoordinatorThreadCreationTrigger::Subagent)
            .created_at(100)
            .updated_at(100)
            .last_activity_at(100)
            .links(vec![CoordinatorThreadLink {
                target_kind: CoordinatorThreadLinkKind::Subagent,
                target_id: "gen:colon:child-1".to_owned(),
                product_id: None,
            }])
            .build();
        db.save_coordinator_thread(&thread).unwrap();

        let evidence = db.coordinator_thread_agent_evidence(Some("gen:colon")).unwrap();
        assert_eq!(evidence.len(), 1);
        assert_eq!(evidence[0].agents.len(), 1);
        let item = &evidence[0].agents["gen:colon:child-1"];
        assert_eq!(item.updated_seq, 20);
        let CoordinatorChatItemKind::Agent(agent) = &item.kind else {
            panic!("expected agent item");
        };
        assert_eq!(agent.status, CoordinatorChatAgentStatus::Completed);

        assert!(db.coordinator_thread_agent_evidence(Some("other")).unwrap().is_empty());
        assert_eq!(db.coordinator_thread_agent_evidence(None).unwrap().len(), 1);
        drop(dir);
    }
}
