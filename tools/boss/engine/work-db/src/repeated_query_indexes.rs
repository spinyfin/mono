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

/// Single source of truth for every index created, analyzed, and verified by
/// this migration: `(index_name, create_index_columns_and_predicate)`.
const INDEX_DEFS: &[(&str, &str)] = &[
    (
        "gatekeeper_followup_proposals_by_item_idx",
        "ON gatekeeper_events(work_item_id) WHERE trigger_kind = 'followup_proposals'",
    ),
    (
        "gatekeeper_followup_proposals_resolved_at_idx",
        "ON gatekeeper_events(CAST(resolved_at AS INTEGER)) WHERE trigger_kind = 'followup_proposals' AND state = 'resolved'",
    ),
    (
        "attention_groups_open_followup_idx",
        "ON attention_groups(CAST(created_at AS INTEGER), id) WHERE kind = 'followup' AND state IN ('open', 'partially_answered')",
    ),
    (
        "host_clock_samples_execution_session_trigger_idx",
        "ON host_clock_samples(execution_id, session_id, trigger) WHERE execution_id IS NOT NULL",
    ),
    (
        "coordinator_history_items_agent_session_idx",
        "ON coordinator_history_items(session_id, json_extract(item_json, '$.kind.session_id')) WHERE item_kind = 'agent'",
    ),
    (
        "idx_coord_thread_links_target_id",
        "ON coordinator_thread_links(target_id)",
    ),
];

fn build_indexes_sql() -> String {
    INDEX_DEFS
        .iter()
        .map(|(name, spec)| format!("CREATE INDEX IF NOT EXISTS {name} {spec};"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn build_analyze_sql() -> String {
    INDEX_DEFS
        .iter()
        .map(|(name, _)| format!("ANALYZE {name};"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    let indexes_sql = build_indexes_sql();
    let analyze_sql = build_analyze_sql();
    crate::recurring_read_indexes::apply_with_stat1_guard(conn, &indexes_sql, &analyze_sql)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expected_index_names() -> Vec<String> {
        let mut names: Vec<String> = INDEX_DEFS.iter().map(|(name, _)| (*name).to_owned()).collect();
        names.sort();
        names
    }

    fn existing_indexes(conn: &Connection) -> Vec<String> {
        let names = expected_index_names();
        let placeholders = std::iter::repeat_n("?", names.len()).collect::<Vec<_>>().join(", ");
        let sql =
            format!("SELECT name FROM sqlite_master WHERE type = 'index' AND name IN ({placeholders}) ORDER BY name");
        conn.prepare(&sql)
            .unwrap()
            .query_map(rusqlite::params_from_iter(names.iter()), |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    #[test]
    fn upgrade_recreates_repeated_query_indexes_and_records_migration() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        let expected = expected_index_names();
        {
            let conn = db.connect().unwrap();
            assert_eq!(existing_indexes(&conn), expected);
            for (index, _) in INDEX_DEFS {
                conn.execute_batch(&format!("DROP INDEX {index}")).unwrap();
            }
            conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [MIGRATION_ID])
                .unwrap();
            assert!(existing_indexes(&conn).is_empty());
        }
        drop(db);

        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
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
        let plan_of = |sql: &str| -> Vec<String> {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let mut rows = stmt.raw_query();
            let mut steps = Vec::new();
            while let Some(row) = rows.next().unwrap() {
                steps.push(row.get::<_, String>(3).unwrap());
            }
            steps
        };

        let followup_groups_plan = plan_of(crate::gatekeeper::FOLLOWUP_CANDIDATE_GROUPS_SQL);
        assert!(
            followup_groups_plan
                .iter()
                .any(|step| step.contains("attention_groups_open_followup_idx")),
            "{followup_groups_plan:#?}"
        );

        let followup_prior_plan = plan_of(crate::gatekeeper::FOLLOWUP_PRIOR_PAYLOADS_SQL);
        assert!(
            followup_prior_plan
                .iter()
                .any(|step| step
                    .contains("SEARCH gatekeeper_events USING INDEX gatekeeper_followup_proposals_by_item_idx")),
            "{followup_prior_plan:#?}"
        );

        let followup_resolved_plan = plan_of(crate::gatekeeper::FOLLOWUP_RESOLVED_SINCE_SQL);
        assert!(
            followup_resolved_plan
                .iter()
                .any(|step| step.contains("gatekeeper_followup_proposals_resolved_at_idx")),
            "{followup_resolved_plan:#?}"
        );

        let host_timing_plan = plan_of(crate::host_timing::LIVE_EXECUTIONS_MISSING_START_SAMPLES_SQL);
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

        let coord_agent_ids_plan = plan_of(crate::coordinator_thread_agents::SUBAGENT_THREAD_IDS_BY_GENERATION_SQL);
        assert!(
            coord_agent_ids_plan.iter().any(|step| step
                .contains("idx_coord_thread_links_by_target (target_kind=? AND target_id>? AND target_id<?)")),
            "{coord_agent_ids_plan:#?}"
        );

        let coord_agent_items_plan = plan_of(crate::coordinator_thread_agents::AGENT_ITEMS_BY_SESSION_SQL);
        assert!(
            coord_agent_items_plan
                .iter()
                .any(|step| step.contains("SEARCH i USING INDEX coordinator_history_items_agent_session_idx")),
            "{coord_agent_items_plan:#?}"
        );

        let coord_work_needed_plan =
            plan_of(crate::coordinator_thread_reconciliation::WORK_RECONCILIATION_LINK_EXISTS_SQL);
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
