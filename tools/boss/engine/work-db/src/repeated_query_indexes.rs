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
    (
        "idx_coord_threads_open_lifecycle",
        "ON coordinator_threads(id) WHERE status IN ('active','reported') AND creation_trigger NOT IN ('manual','ongoing_effort')",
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

        let coord_agent_ids_plan = plan_of(
            crate::coordinator::coordinator_threads::reconciliation::agents::SUBAGENT_THREAD_IDS_BY_GENERATION_SQL,
        );
        assert!(
            coord_agent_ids_plan.iter().any(|step| step
                .contains("idx_coord_thread_links_by_target (target_kind=? AND target_id>? AND target_id<?)")),
            "{coord_agent_ids_plan:#?}"
        );

        let coord_agent_items_plan =
            plan_of(crate::coordinator::coordinator_threads::reconciliation::agents::AGENT_ITEMS_BY_SESSION_SQL);
        assert!(
            coord_agent_items_plan
                .iter()
                .any(|step| step.contains("SEARCH i USING INDEX coordinator_history_items_agent_session_idx")),
            "{coord_agent_items_plan:#?}"
        );

        let coord_work_needed_plan =
            plan_of(crate::coordinator::coordinator_threads::reconciliation::WORK_RECONCILIATION_LINK_EXISTS_SQL);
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

    #[test]
    #[ignore = "Generates a ~2 GB database to measure before/after read_volume pages and lock hold times"]
    fn measure_repeated_query_read_volume_at_2gb() {
        use crate::db_diagnostics::read_volume::measure;
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        let product = db
            .create_product(crate::CreateProductInput::builder().name("Scale").build())
            .unwrap();
        let pid = product.id.clone();

        {
            let conn = db.connect().unwrap();
            conn.execute_batch(
                "PRAGMA synchronous = OFF;
                 PRAGMA journal_mode = MEMORY;
                 PRAGMA cache_size = -64000;
                 BEGIN;",
            )
            .unwrap();
            // Seed tasks, executions, attention groups, attentions, and ~500 MB of gatekeeper_events.
            conn.execute_batch(&format!(
                "WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 20000)
                 INSERT INTO tasks(id, product_id, kind, name, description, status, created_at, updated_at)
                 SELECT printf('task_s_%05d', n), '{pid}', 'chore', 'Scale task', 'desc',
                        CASE WHEN n <= 5 THEN 'active' ELSE 'done' END,
                        CAST(1760000000 + n AS TEXT), CAST(1760000000 + n AS TEXT) FROM s;
                 WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 20000)
                 INSERT INTO work_executions(id, work_item_id, kind, status, repo_remote_url, host_id, created_at, started_at, finished_at)
                 SELECT printf('exec_s_%05d', n), printf('task_s_%05d', n), 'chore_implementation',
                        CASE WHEN n <= 5 THEN 'running' ELSE 'completed' END,
                        'https://example.invalid/scale', 'local',
                        CAST(1760000000 + n AS TEXT), CAST(1760000010 + n AS TEXT),
                        CASE WHEN n <= 5 THEN NULL ELSE CAST(1760000100 + n AS TEXT) END FROM s;
                 WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 1000)
                 INSERT INTO attention_groups(id, product_id, kind, association_task_id, source_kind, source_task_id, grouping_key, state, created_at)
                 SELECT printf('grp_s_%04d', n), '{pid}', 'followup', printf('task_s_%05d', n),
                        'worker', printf('task_s_%05d', n), printf('gk_s_%04d', n),
                        CASE WHEN n = 1 THEN 'open' ELSE 'dismissed' END,
                        CAST(1760000000 + n AS TEXT) FROM s;
                 WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 1000)
                 INSERT INTO attentions(id, group_id, ordinal, answer_state, created_at)
                 SELECT printf('atn_s_%04d', n), printf('grp_s_%04d', n), 0,
                        CASE WHEN n = 1 THEN 'open' ELSE 'answered' END,
                        CAST(1760000000 + n AS TEXT) FROM s;
                 WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 20000)
                 INSERT INTO gatekeeper_events(id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json,
                     task_snapshot_updated_at, task_description_sha256, state, disposition, created_at, resolved_at)
                 SELECT printf('gk_s_%05d', n), printf('task_s_%05d', n), '{pid}', printf('exec_s_%05d', n),
                        CASE WHEN n % 5 = 0 THEN 'followup_proposals' ELSE 'live_blocked' END,
                        CASE WHEN n = 1 THEN '{{\"group_id\":\"grp_s_0001\",\"proposals\":[{{\"attention_id\":\"atn_s_0001\"}}]}}'
                             ELSE printf('{{\"pad\":\"%s\"}}', hex(zeroblob(12000))) END,
                        '1760000000', 'sha', 'resolved', 'answered',
                        CAST(1760000000 + n AS TEXT), CAST(1760000030 + n AS TEXT) FROM s;
                 INSERT INTO engine_host_sessions(id, host_id, boot_id, clock_pair, started_at_wall_unix_ms, last_observed_wall_unix_ms, last_observed_continuous_ns, last_observed_awake_ns, last_observed_read_uncertainty_ns, exit_kind)
                 VALUES ('sess_s_1', 'local', 'boot_1', 'mach_continuous', 1760000000000, 1760000000000, 1000, 1000, 100, 'live');
                 WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 250000)
                 INSERT INTO host_clock_samples(id, session_id, host_id, boot_id, clock_pair, units, wall_unix_ms, continuous_ns, awake_ns, read_uncertainty_ns, trigger, execution_id)
                 SELECT printf('hcs_%06d', n), 'sess_s_1', 'local', 'boot_1', 'mach_continuous', 'ns',
                        1760000000000 + n, 1000 + n, 1000 + n, 100,
                        CASE WHEN n % 20 = 0 THEN 'execution_start' ELSE 'periodic' END,
                        CASE WHEN n % 20 = 0 THEN printf('exec_s_%05d', (n % 20000) + 1) ELSE NULL END FROM s;
                 INSERT INTO coordinator_history_sessions(session_id, source_key, source_kind, generation_id, driver, started_at)
                 VALUES ('gen:scale1', 'scale1', 'chat_generation', 'scale1', 'claude', 1760000000000);
                 WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 5000)
                 INSERT INTO coordinator_history_turns(turn_uid, session_id, turn_seq, primary_product_id, product_source, started_at, ended_at)
                 SELECT printf('gen:scale1:turn:%05d', n), 'gen:scale1', n, '{pid}', 'unscoped',
                        1760000000000 + n * 1000, 1760000000500 + n * 1000 FROM s;
                 WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 50000)
                 INSERT INTO coordinator_history_items(item_uid, session_id, turn_uid, item_id, item_seq, created_at, item_kind, item_json)
                 SELECT printf('gen:scale1:item:%06d', n), 'gen:scale1', printf('gen:scale1:turn:%05d', (n % 5000) + 1),
                        printf('item_%06d', n), n, 1760000000000 + n,
                        CASE WHEN n = 1 THEN 'agent' ELSE 'message' END,
                        CASE WHEN n = 1 THEN '{{\"id\":\"item_000001\",\"seq\":1,\"updated_seq\":1,\"ts_ms\":1760000000001,\"kind\":{{\"type\":\"agent\",\"session_id\":\"child_scale_1\",\"name\":\"worker\",\"status\":\"completed\"}}}}'
                             ELSE printf('{{\"pad\":\"%s\"}}', hex(zeroblob(14000))) END FROM s;
                 WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 5000)
                 INSERT INTO coordinator_threads(id, primary_product_id, product_source, title, title_source, status, creation_trigger, created_at, updated_at, last_activity_at, reported_at)
                 SELECT printf('thr_s_%05d', n), '{pid}', 'explicit', 'Scale thread', 'manual',
                        CASE WHEN n = 1 THEN 'active' ELSE 'resolved' END,
                        CASE WHEN n = 1 THEN 'subagent' ELSE 'work_item' END,
                        1760000000000 + n, 1760000000000 + n, 1760000000000 + n, 1760000000000 + n FROM s;
                 INSERT INTO coordinator_thread_links(thread_id, target_kind, target_id, created_at)
                 VALUES ('thr_s_00001', 'subagent', 'scale1:child_scale_1', 1760000000001);
                 WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 20000)
                 INSERT INTO coordinator_thread_links(thread_id, target_kind, target_id, created_at)
                 SELECT printf('thr_s_%05d', (n % 5000) + 1), 'work_item', printf('task_s_%05d', n), 1760000000000 + n FROM s;
                 COMMIT;
                 ANALYZE;
                 DELETE FROM sqlite_stat4;
                 ANALYZE sqlite_schema;"
            ))
            .unwrap();
        }

        let size_bytes = std::fs::metadata(&path).unwrap().len();
        eprintln!(
            "Generated DB size: {} bytes ({:.2} GiB)",
            size_bytes,
            size_bytes as f64 / (1024.0 * 1024.0 * 1024.0)
        );

        // Measure AFTER (with migration indexes intact).
        let (_, m_followup_after) = measure(|| db.enqueue_pending_followup_batches(4).unwrap());
        let (_, m_resolved_after) = measure(|| db.count_followup_events_resolved_since(0).unwrap());
        let (_, m_host_after) = measure(|| {
            db.live_execution_ids_missing_start_samples("local", "sess_s_1")
                .unwrap()
        });
        let (_, m_agent_after) = measure(|| db.coordinator_thread_agent_evidence(Some("scale1")).unwrap());
        let (_, m_reconcile_after) = measure(|| {
            db.coordinator_work_reconciliation_needed(&["task_s_00001".to_owned()])
                .unwrap()
        });
        let (_, m_lifecycle_after) = measure(|| db.finish_coordinator_threads(1_760_000_010_000, &|_| None).unwrap());
        let (_, m_settle_after) = measure(|| db.settle_coordinator_threads(1_760_000_010_000).unwrap());

        eprintln!("=== AFTER (with repeated_query_indexes) ===");
        for (name, m) in [
            ("enqueue_pending_followup_batches", m_followup_after),
            ("count_followup_events_resolved_since", m_resolved_after),
            ("live_execution_ids_missing_start_samples", m_host_after),
            ("coordinator_thread_agent_evidence", m_agent_after),
            ("coordinator_work_reconciliation_needed", m_reconcile_after),
            ("finish_coordinator_threads", m_lifecycle_after),
            ("settle_coordinator_threads", m_settle_after),
        ] {
            eprintln!(
                "  {name:42} pages={:8} held={:8.2}ms stmts={} full_scans={}",
                m.pages,
                m.held.as_secs_f64() * 1000.0,
                m.statements,
                m.full_scan_steps
            );
        }

        // Drop the migration indexes and measure BEFORE queries using the same WorkDb connection instrumentation.
        {
            let conn = db.connect().unwrap();
            for (index, _) in INDEX_DEFS {
                conn.execute_batch(&format!("DROP INDEX IF EXISTS {index};")).unwrap();
            }
            conn.execute_batch("ANALYZE; DELETE FROM sqlite_stat4; ANALYZE sqlite_schema;")
                .unwrap();
        }
        let (_, m_followup_before) = measure(|| {
            let mut conn = db.connect().unwrap();
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            let c = tx.query_row("SELECT COUNT(*) FROM gatekeeper_events WHERE work_item_id = 'task_s_00001' AND trigger_kind = 'followup_proposals' AND COALESCE(disposition, '') != 'superseded_by_newer_event'", [], |r| r.get::<_, i64>(0)).unwrap();
            tx.commit().unwrap();
            c
        });
        let (_, m_resolved_before) = measure(|| db.count_followup_events_resolved_since(0).unwrap());
        let (_, m_host_before) = measure(|| {
            let conn = db.connect().unwrap();
            conn.query_row("SELECT COUNT(*) FROM work_executions we WHERE COALESCE(we.host_id, 'local') = 'local' AND we.status IN ('running', 'waiting_human') AND NOT EXISTS (SELECT 1 FROM host_clock_samples s WHERE s.execution_id = we.id AND s.session_id = 'sess_s_1' AND s.trigger IN ('execution_start', 'execution_recovery', 'execution_uncertain'))", [], |r| r.get::<_, i64>(0)).unwrap()
        });
        let (_, m_agent_before) = measure(|| {
            let conn = db.connect().unwrap();
            conn.query_row("SELECT COUNT(*) FROM coordinator_history_items i JOIN coordinator_history_turns h ON h.turn_uid = i.turn_uid JOIN coordinator_history_sessions s ON s.session_id = h.session_id JOIN coordinator_thread_links l ON substr(l.target_id, 1, length(s.generation_id) + 1) = s.generation_id || ':' WHERE i.item_kind = 'agent' AND l.target_kind = 'subagent' AND s.generation_id = 'scale1'", [], |r| r.get::<_, i64>(0)).unwrap()
        });
        let (_, m_reconcile_before) = measure(|| {
            db.coordinator_work_reconciliation_needed(&["task_s_00001".to_owned()])
                .unwrap()
        });
        let (_, m_lifecycle_before) = measure(|| db.finish_coordinator_threads(1_760_000_010_000, &|_| None).unwrap());
        let (_, m_settle_before) = measure(|| db.settle_coordinator_threads(1_760_000_010_000).unwrap());

        eprintln!("=== BEFORE (without repeated_query_indexes) ===");
        for (name, m) in [
            ("enqueue_pending_followup_batches (prior lookup)", m_followup_before),
            ("count_followup_events_resolved_since", m_resolved_before),
            ("live_execution_ids_missing_start_samples", m_host_before),
            ("coordinator_thread_agent_evidence", m_agent_before),
            ("coordinator_work_reconciliation_needed", m_reconcile_before),
            ("finish_coordinator_threads", m_lifecycle_before),
            ("settle_coordinator_threads", m_settle_before),
        ] {
            eprintln!(
                "  {name:48} pages={:8} held={:8.2}ms stmts={} full_scans={}",
                m.pages,
                m.held.as_secs_f64() * 1000.0,
                m.statements,
                m.full_scan_steps
            );
        }

        drop(dir);
    }
}
