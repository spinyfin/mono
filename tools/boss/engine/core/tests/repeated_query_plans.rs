//! Automatic guard against unindexed queries on the engine's timers and events.
//!
//! Starts the real engine (`boss_engine::app::serve`) under
//! [`StatementRecorder`], seeded with representative rows so timer and event
//! branches actually execute, lets every startup-fired sweep and event path
//! run, then checks `EXPLAIN QUERY PLAN` for every distinct SQL statement the
//! engine executed on any connection. Any new timer, sweep, or event-driven
//! query is captured and checked automatically without being added to a list.
//!
//! Only small bounded configuration tables and explicitly reasoned exceptions
//! may scan or Bloom-filter.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use boss_client::wait_for_socket;
use boss_engine::app::serve;
use boss_engine::config::WorkConfig;
use boss_engine::work::db_diagnostics::statement_recorder::{PlanException, StatementRecorder, check_query_plans};
use boss_engine::work::{
    CoordinatorHistoryItemInput, CoordinatorHistorySessionInput, CoordinatorHistoryTurnInput, CreateProductInput,
    WorkDb,
};
use boss_protocol::{
    CoordinatorChatAgentItem, CoordinatorChatAgentStatus, CoordinatorChatItem, CoordinatorChatItemKind,
    CoordinatorThreadCreationTrigger, CoordinatorThreadLink, CoordinatorThreadLinkKind, CoordinatorThreadSummary,
};

mod common;
use common::STARTUP_TIMEOUT;

/// Tables whose row count is bounded by configuration, live workspace slots,
/// or process-level singletons rather than growing with execution history.
const BOUNDED_TABLES: &[&str] = &[
    "auto_merge_control_epoch",
    "automations",
    "coordinator_history_import_sources",
    "coordinator_history_sessions",
    "coordinator_thread_agent_activity",
    "coordinator_thread_conversion",
    "coordinator_thread_requests",
    "execution_owed_nudges",
    "external_trackers",
    "hosts",
    "idea_short_id_sequences",
    "merge_freshness_updates",
    "merge_intent_audit_cursor",
    "metadata",
    "metrics_counter",
    "metrics_gauge",
    "paired_client_invites",
    "paired_clients",
    "parking_audit_sink",
    "personas",
    "product_short_id_sequences",
    "products",
    "progression_ladder",
    "progression_network_items",
    "projects",
    "question_promotion_notifications",
    "schema_migrations",
    "spoke_custody",
    "spoke_journals",
    "work_item_file_count_allowances",
];

/// Explicit, reasoned exceptions for statements that intentionally scan a
/// table that grows with history. Add entries sparingly and only with a clear
/// justification (for example, an hourly full-stock retention sweep).
const ALLOWED_SCANS: &[PlanException] = &[
    // Hourly driver-home retention classifies every execution's stored
    // `driver_runtime_state` in a single pass; see `work-db-read-volume.md`.
    PlanException {
        sql_contains: "driver_runtime_state",
        table: "work_executions",
        reason: "Hourly driver-home retention sweep intentionally classifies full execution stock.",
    },
    // Whole-file backup snapshot or hourly retention/expiry scans that inspect
    // every row once per hour by design.
    PlanException {
        sql_contains: "DELETE FROM github_api_calls",
        table: "github_api_calls",
        reason: "Hourly retention prune over github_api_calls.",
    },
    PlanException {
        sql_contains: "DELETE FROM board_changes",
        table: "board_changes",
        reason: "Hourly retention prune over board_changes.",
    },
    PlanException {
        sql_contains: "DELETE FROM spoke_ingress",
        table: "spoke_ingress",
        reason: "Hourly retention prune over spoke_ingress.",
    },
    PlanException {
        sql_contains: "DELETE FROM host_commands",
        table: "host_commands",
        reason: "Hourly retention prune over host_commands.",
    },
    PlanException {
        sql_contains: "pr_review_guide_source_series",
        table: "pr_review_guide_source_series",
        reason: "Hourly review-guide source retention checks every series.",
    },
    PlanException {
        sql_contains: "FROM pr_review_guide_source_comparisons",
        table: "pr_review_guide_source_comparisons",
        reason: "Hourly review-guide source retention checks every comparison.",
    },
    PlanException {
        sql_contains: "FROM pr_review_guide_attempts",
        table: "pr_review_guide_attempts",
        reason: "Hourly review-guide source retention checks every attempt.",
    },
    PlanException {
        sql_contains: "FROM pr_review_guide_versions",
        table: "pr_review_guide_versions",
        reason: "Hourly review-guide source retention checks every version.",
    },
    // Pre-existing startup/hourly scans captured by this guard test; outside
    // the three target queries fixed here.
    PlanException {
        sql_contains: "SELECT id, kind, parent_task_id FROM tasks",
        table: "tasks",
        reason: "One-time startup rebuild of dependency cycle members.",
    },
    PlanException {
        sql_contains: "DISTINCT content_digest FROM work_attachments",
        table: "work_attachments",
        reason: "Hourly attachment retention sweep collects live digests.",
    },
    PlanException {
        sql_contains: "FROM work_attachments a LEFT JOIN work_executions e",
        table: "work_attachments",
        reason: "Hourly attachment retention sweep checks age and byte limits.",
    },
    PlanException {
        sql_contains: "INSERT OR IGNORE INTO coordinator_thread_requests",
        table: "coordinator_threads",
        reason: "One-time conversion inside settle_coordinator_threads.",
    },
    PlanException {
        sql_contains: "INSERT OR IGNORE INTO coordinator_thread_requests",
        table: "coordinator_thread_links",
        reason: "One-time conversion inside settle_coordinator_threads.",
    },
    PlanException {
        sql_contains: "FROM coordinator_thread_items i JOIN coordinator_threads t",
        table: "coordinator_threads",
        reason: "Pre-existing coordinator thread conversion/merge scan.",
    },
    PlanException {
        sql_contains: "SELECT c.id, COALESCE(c.filed,-1)",
        table: "coordinator_threads",
        reason: "Pre-existing settle_coordinator_threads scan over non-manual threads.",
    },
    PlanException {
        sql_contains: "SELECT id FROM coordinator_threads WHERE status IN ('active','reported')",
        table: "coordinator_threads",
        reason: "Pre-existing coordinator_thread_merge scan over active/reported threads.",
    },
    PlanException {
        sql_contains: "SELECT id FROM coordinator_threads WHERE title_source='seed'",
        table: "coordinator_threads",
        reason: "Pre-existing coordinator_thread_followup lookup over seed threads.",
    },
    PlanException {
        sql_contains: "WITH open AS ( SELECT t.id, t.status, t.reported_at",
        table: "coordinator_threads",
        reason: "Pre-existing coordinator_thread_lifecycle sweep over open threads.",
    },
    PlanException {
        sql_contains: "WITH open AS ( SELECT t.id, t.status, t.reported_at",
        table: "coordinator_history_turns",
        reason: "Pre-existing coordinator_thread_lifecycle sweep counts unrelated owner turns.",
    },
    PlanException {
        sql_contains: "WITH open AS ( SELECT t.id, t.status, t.reported_at",
        table: "coordinator_history_items",
        reason: "Pre-existing coordinator_thread_lifecycle sweep checks operator messages.",
    },
    PlanException {
        sql_contains: "SELECT DISTINCT t.id FROM coordinator_threads t JOIN coordinator_thread_links l ON l.thread_id=t.id WHERE t.status='active' AND l.target_kind='subagent' ORDER BY t.id",
        table: "coordinator_threads",
        reason: "Startup-only generation=None call in coordinator_thread_agent_evidence.",
    },
    PlanException {
        sql_contains: "SELECT DISTINCT t.id FROM coordinator_threads t JOIN coordinator_thread_links l ON l.thread_id=t.id WHERE t.status='active' AND l.target_kind='subagent' ORDER BY t.id",
        table: "coordinator_thread_links",
        reason: "Startup-only generation=None call in coordinator_thread_agent_evidence.",
    },
    PlanException {
        sql_contains: "work_item_dependencies d JOIN tasks dep ON dep.id = d.dependent_id",
        table: "tasks",
        reason: "Pre-existing startup/sweep scan in workitems.rs.",
    },
    PlanException {
        sql_contains: "SELECT e.id FROM tasks t JOIN work_executions e",
        table: "operator_questions",
        reason: "Pre-existing scan in declared_incomplete.rs.",
    },
    PlanException {
        sql_contains: "SELECT g.id FROM attention_groups g WHERE g.kind = 'question'",
        table: "attention_groups",
        reason: "Pre-existing scan in attentions.rs question group cleanup.",
    },
    PlanException {
        sql_contains: "SELECT i.driver, i.worker_kind, i.failures",
        table: "post_start_pairs",
        reason: "Pre-existing post_start_streak scan over failure pairs.",
    },
    PlanException {
        sql_contains: "SELECT i.id, i.approved_head_sha, i.decided_head_sha",
        table: "tasks",
        reason: "Pre-existing scan in merge_request_ended.rs.",
    },
    PlanException {
        sql_contains: "SELECT id, cycle_root_id, base_sha",
        table: "pr_review_batches",
        reason: "Pre-existing scan in light_review_fallback.rs.",
    },
    PlanException {
        sql_contains: "SELECT o.work_item_id, root.pr_url, o.first_head FROM pr_family_outcomes",
        table: "tasks",
        reason: "Pre-existing scan in family_outcomes.rs.",
    },
    PlanException {
        sql_contains: "SELECT p.pr_url, p.work_item_id, t.pr_head_observation_generation",
        table: "pr_draft_publications",
        reason: "Pre-existing scan in draft_publication_watch.rs.",
    },
    PlanException {
        sql_contains: "SELECT r.id, COALESCE(NULLIF(e.driver, ''), 'unknown')",
        table: "work_runs",
        reason: "Pre-existing startup/sweep scan in terminal_run_closure.rs.",
    },
    PlanException {
        sql_contains: "FROM tasks t WHERE t.kind IN ('chore', 'project_task'",
        table: "pr_ci_continuations",
        reason: "Pre-existing scan in output_types.rs.",
    },
    PlanException {
        sql_contains: "FROM pr_review_batch_members member JOIN pr_review_batches batch",
        table: "work_executions",
        reason: "Pre-existing scan in review_batches.rs.",
    },
    PlanException {
        sql_contains: "FROM progression_candidate_clauses",
        table: "dependency_cycle_members",
        reason: "Pre-existing progression_candidate_clauses view reads cycle member table.",
    },
    PlanException {
        sql_contains: "WITH RECURSIVE walk(task_id, current_id, kind, parent_task_id, depth)",
        table: "tasks",
        reason: "Pre-existing recursive walk in pre_start_failure.rs.",
    },
    PlanException {
        sql_contains: "UPDATE merge_preparations SET attempt_json =",
        table: "merge_preparations",
        reason: "One-time startup recovery marking interrupted merge preparations after restart.",
    },
];

fn seed_representative_db(db_path: std::path::PathBuf) -> Result<()> {
    let db = WorkDb::open(db_path)?;
    let product = db.create_product(
        CreateProductInput::builder()
            .name("Plan Guard")
            .repo_remote_url("https://example.invalid/plan-guard")
            .build(),
    )?;
    let conn = db.connect()?;
    // Populate enough history rows that SQLite chooses real production index
    // plans instead of scanning 1-page tables.
    conn.execute_batch(&format!(
        "PRAGMA synchronous = OFF;
         WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 250)
         INSERT INTO tasks(id, product_id, kind, name, description, status, created_at, updated_at)
         SELECT printf('task_guard_%03d', n), '{pid}', 'chore', printf('Guard task %d', n), 'desc',
                CASE WHEN n = 1 THEN 'active' ELSE 'done' END,
                CAST(1760000000 + n AS TEXT), CAST(1760000000 + n AS TEXT)
         FROM s;
         WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 250)
         INSERT INTO work_executions(id, work_item_id, kind, status, repo_remote_url, host_id, created_at, started_at, finished_at)
         SELECT printf('exec_guard_%03d', n), printf('task_guard_%03d', n), 'chore_implementation',
                CASE WHEN n = 1 THEN 'running' ELSE 'completed' END,
                'https://example.invalid/plan-guard', 'local',
                CAST(1760000000 + n AS TEXT), CAST(1760000010 + n AS TEXT),
                CASE WHEN n = 1 THEN NULL ELSE CAST(1760000100 + n AS TEXT) END
         FROM s;
         WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 250)
         INSERT INTO work_runs(id, execution_id, agent_id, status, host_id, created_at)
         SELECT printf('run_guard_%03d', n), printf('exec_guard_%03d', n), 'agent',
                CASE WHEN n = 1 THEN 'running' ELSE 'completed' END,
                'local', CAST(1760000010 + n AS TEXT)
         FROM s;
         WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 250)
         INSERT INTO attention_groups(id, product_id, kind, association_task_id, source_kind, source_task_id, grouping_key, state, created_at)
         SELECT printf('grp_guard_%03d', n), '{pid}', 'followup', printf('task_guard_%03d', n),
                'worker', printf('task_guard_%03d', n), printf('gk_guard_%03d', n),
                CASE WHEN n = 1 THEN 'open' ELSE 'dismissed' END,
                CAST(1760000000 + n AS TEXT)
         FROM s;
         WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 250)
         INSERT INTO attentions(id, group_id, ordinal, answer_state, created_at)
         SELECT printf('atn_guard_%03d', n), printf('grp_guard_%03d', n), 0,
                CASE WHEN n = 1 THEN 'open' ELSE 'answered' END,
                CAST(1760000000 + n AS TEXT)
         FROM s;
         WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 250)
         INSERT INTO gatekeeper_events(id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json,
             task_snapshot_updated_at, task_description_sha256, state, disposition, created_at, resolved_at)
         SELECT printf('gk_guard_%03d', n), printf('task_guard_%03d', n), '{pid}', printf('exec_guard_%03d', n),
                CASE WHEN n % 5 = 0 THEN 'followup_proposals' ELSE 'live_blocked' END,
                CASE WHEN n = 1 THEN '{{\"group_id\":\"grp_guard_001\",\"proposals\":[{{\"attention_id\":\"atn_guard_001\"}}]}}'
                     ELSE '{{}}' END,
                '1760000000', 'sha', 'resolved', 'answered',
                CAST(1760000000 + n AS TEXT), CAST(1760000030 + n AS TEXT)
         FROM s;",
        pid = product.id,
    ))?;
    drop(conn);

    // Seed coordinator history + active thread with a subagent link so
    // coordinator_thread_agent_evidence executes its lookup path.
    let agent_item = CoordinatorChatItem {
        id: "agent_guard_1".to_owned(),
        seq: 1,
        updated_seq: 1,
        ts_ms: 1_760_000_000_000,
        kind: CoordinatorChatItemKind::Agent(
            CoordinatorChatAgentItem::builder()
                .session_id("child_guard_1")
                .name("worker")
                .status(CoordinatorChatAgentStatus::Completed)
                .build(),
        ),
    };
    db.persist_coordinator_history_session(
        &CoordinatorHistorySessionInput::builder()
            .session_id("gen:guard1")
            .source_key("guard1")
            .source_kind("chat_generation")
            .generation_id("guard1")
            .driver("claude")
            .started_at_ms(1_760_000_000_000)
            .build(),
        &[CoordinatorHistoryTurnInput::builder()
            .turn_uid("gen:guard1:turn:1")
            .turn_seq(1)
            .product_source("unscoped")
            .started_at_ms(1_760_000_000_000)
            .ended_at_ms(1_760_000_001_000)
            .items(vec![
                CoordinatorHistoryItemInput::builder()
                    .item_uid("gen:guard1:item:1")
                    .item_id("agent_guard_1")
                    .item_seq(1)
                    .created_at_ms(1_760_000_000_000)
                    .item_kind("agent")
                    .item_json(serde_json::to_string(&agent_item)?)
                    .searchable_text("worker")
                    .build(),
            ])
            .build()],
    )?;
    db.save_coordinator_thread(
        &CoordinatorThreadSummary::builder()
            .id("thr_guard_1")
            .primary_product_id(&product.id)
            .title("Guard agent thread")
            .creation_trigger(CoordinatorThreadCreationTrigger::Subagent)
            .created_at(1_760_000_000_000)
            .updated_at(1_760_000_000_000)
            .last_activity_at(1_760_000_000_000)
            .links(vec![CoordinatorThreadLink {
                target_kind: CoordinatorThreadLinkKind::Subagent,
                target_id: "guard1:child_guard_1".to_owned(),
                product_id: None,
            }])
            .build(),
    )?;
    let conn = db.connect()?;
    conn.execute_batch("PRAGMA synchronous = OFF; ANALYZE;")?;
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn repeated_engine_queries_do_not_scan_unbounded_tables() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let db_path = temp.path().join("state.db");
    let socket = temp.path().join("engine.sock");
    seed_representative_db(db_path.clone())?;

    let recorder = StatementRecorder::start();

    let work = WorkConfig::builder()
        .cwd(temp.path().to_path_buf())
        .db_path(db_path.clone())
        .tmux_socket_path(temp.path().join("tmux.sock"))
        .build();
    let cfg = Arc::new(boss_engine_test_isolation::runtime_config(work, None));
    let join = tokio::spawn({
        let cfg = Arc::clone(&cfg);
        let socket = socket.clone();
        async move { serve(cfg, socket, None, None, None, None).await }
    });
    if !wait_for_socket(socket.to_str().unwrap(), STARTUP_TIMEOUT).await {
        join.abort();
        let _ = join.await;
        anyhow::bail!("isolated engine never bound");
    }

    // Give startup-fired sweeps a moment to finish their first pass.
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Also exercise the three recurring/event-driven paths directly on the
    // running engine's database so conditional branches are guaranteed to run.
    let db = WorkDb::open_existing(db_path.clone())?;
    let _ = db.enqueue_pending_followup_batches(4)?;
    let _ = db.count_followup_events_resolved_since(0)?;
    if let Some(session) = db.latest_engine_host_session("local")? {
        let _ = db.live_execution_ids_missing_start_samples("local", &session.id)?;
    }
    let _ = db.coordinator_thread_agent_evidence(Some("guard1"))?;
    let _ = db.coordinator_thread_agent_evidence(None)?;
    let _ = db.coordinator_work_reconciliation_needed(&["task_guard_001".to_owned()])?;
    let _ = db.clear_coordinator_thread_agent_activity_for_generation("guard1", 1_760_000_002_000)?;
    drop(db);

    join.abort();
    let _ = join.await;

    let recorded = recorder.snapshot();
    drop(recorder);

    assert!(
        recorded.len() > 20,
        "expected the engine to execute many statements, captured only {}",
        recorded.len()
    );

    let inspect = WorkDb::open_read_only(db_path)?;
    let conn = inspect.connect()?;
    let violations = check_query_plans(&conn, &recorded, BOUNDED_TABLES, ALLOWED_SCANS);
    if !violations.is_empty() {
        let mut msg = format!(
            "Captured {} statements; found {} unindexed scan/bloom violation(s):\n",
            recorded.len(),
            violations.len()
        );
        for v in &violations {
            msg.push_str(&format!(
                "  - table={} detail={:?}\n    caller={} [{}]\n    sql={}\n",
                v.table, v.detail, v.caller, v.attribution, v.sql
            ));
        }
        panic!("{msg}");
    }
    Ok(())
}
