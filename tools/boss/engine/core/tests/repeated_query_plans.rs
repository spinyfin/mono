//! Query-plan regression guard for engine startup sweeps and recurring queries.
//!
//! Starts the real engine (`boss_engine::app::serve`) under
//! [`StatementRecorder`] on a database seeded with 250 historical rows per core
//! table, lets startup-fired background sweeps run, and directly exercises the
//! recurring follow-up, host-timing, and coordinator-thread query paths whose
//! timers are delayed or conditional on specific row states.
//!
//! Checks `EXPLAIN QUERY PLAN` (including parameterized statements via
//! `raw_query`) for every distinct SQL statement recorded using
//! `boss_query_plan_guard::check_query_plans`. Fails on:
//! - full table scans, non-exempt index scans, Bloom filters, or `USING AUTOMATIC`
//!   indexes over tables not listed in [`BOUNDED_TABLES`] or [`ALLOWED_SCANS`],
//! - partial indexes not explicitly listed in [`LIVE_SUBSET_INDEXES`],
//! - unresolved scan targets, and
//! - prepare/explain failures.
//!
//! Note on coverage scope: this test deterministically exercises the startup
//! sweep pass and the named recurring/conditional query paths listed in
//! [`REQUIRED_PATHS`], asserting that each contributed at least one recorded
//! statement. Delayed timers and RPC/hook/worker-event handlers that do not
//! fire during startup are not automatically triggered by `serve` alone.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use boss_client::wait_for_socket;
use boss_engine::app::serve;
use boss_engine::config::WorkConfig;
use boss_engine::work::db_diagnostics::statement_recorder::StatementRecorder;
use boss_engine::work::{
    CoordinatorHistoryItemInput, CoordinatorHistorySessionInput, CoordinatorHistoryTurnInput, CreateProductInput,
    WorkDb,
};
use boss_protocol::{
    CoordinatorChatAgentItem, CoordinatorChatAgentStatus, CoordinatorChatItem, CoordinatorChatItemKind,
    CoordinatorThreadCreationTrigger, CoordinatorThreadLink, CoordinatorThreadLinkKind, CoordinatorThreadSummary,
};
use boss_query_plan_guard::{LiveSubsetIndex, PlanCheckConfig, PlanException, check_query_plans};

mod common;
use common::STARTUP_TIMEOUT;

/// Tables whose row count is bounded by configuration, live workspace slots,
/// or process-level singletons rather than growing with execution history.
const BOUNDED_TABLES: &[&str] = &[
    "auto_merge_control_epoch",           // singleton row (id = 1)
    "automations",                        // operator-configured automations (tens of rows)
    "coordinator_history_import_sources", // one row per configured import source
    "coordinator_thread_agent_activity",  // live active-thread agent status rows only
    "coordinator_thread_conversion",      // singleton migration marker (id = 1)
    "execution_owed_nudges",              // active in-flight executions owed a nudge
    "external_trackers",                  // configured tracker integrations
    "hosts",                              // registered worker hosts (small fleet)
    "idea_short_id_sequences",            // one counter row per product
    "merge_freshness_updates",            // bounded in-flight PR freshness queue
    "merge_intent_audit_cursor",          // singleton cursor row
    "metadata",                           // small engine key-value config table
    "metrics_counter",                    // fixed set of registered metric names
    "metrics_gauge",                      // fixed set of registered metric names
    "paired_client_invites",              // pending short-lived invite codes
    "paired_clients",                     // paired owner devices
    "parking_audit_sink",                 // singleton/small audit cursor table
    "personas",                           // configured worker personas
    "product_short_id_sequences",         // one counter row per product
    "products",                           // configured products (tens of rows)
    "progression_ladder",                 // configured progression stages
    "progression_network_items",          // active progression network entries
    "projects",                           // active/configured projects
    "question_promotion_notifications",   // pending promotion notifications
    "schema_migrations",                  // fixed count of schema migrations
    "spoke_custody",                      // configured spoke leases
    "spoke_journals",                     // one row per registered spoke
    "work_item_file_count_allowances",    // live per-item allowance overrides
];

/// Partial indexes whose `WHERE` predicate restricts them to a bounded live
/// subset rather than growing with historical rows.
const LIVE_SUBSET_INDEXES: &[LiveSubsetIndex] = &[
    LiveSubsetIndex {
        name: "attention_groups_open_followup_idx",
        reason: "Contains only open/partially_answered followup groups.",
    },
    LiveSubsetIndex {
        name: "work_executions_ready_idx",
        reason: "Contains only non-terminal executions.",
    },
];

/// Explicit, reasoned exceptions for statements that intentionally scan a
/// table that grows with history. Each entry states the query's cadence and
/// what bounds the cost.
const ALLOWED_SCANS: &[PlanException] = &[
    // Hourly driver-home retention classifies every execution's stored
    // `driver_runtime_state` in a single pass; see `work-db-read-volume.md`.
    PlanException {
        sql_contains: "driver_runtime_state IS NOT NULL AND driver_runtime_state != ''",
        table: "work_executions",
        reason: "Hourly driver-home retention sweep intentionally classifies all executions with non-empty driver_runtime_state.",
    },
    // Hourly retention/expiry sweeps that inspect every row once per hour by design.
    PlanException {
        sql_contains: "DELETE FROM github_api_calls",
        table: "github_api_calls",
        reason: "Hourly retention prune deletes expired rows from github_api_calls.",
    },
    PlanException {
        sql_contains: "DELETE FROM board_changes",
        table: "board_changes",
        reason: "Hourly retention prune deletes expired rows from board_changes.",
    },
    PlanException {
        sql_contains: "DELETE FROM spoke_ingress",
        table: "spoke_ingress",
        reason: "Hourly retention prune deletes expired rows from spoke_ingress.",
    },
    PlanException {
        sql_contains: "DELETE FROM host_commands",
        table: "host_commands",
        reason: "Hourly retention prune deletes expired rows from host_commands.",
    },
    PlanException {
        sql_contains: "DELETE FROM pr_review_guide_versions WHERE id IN (",
        table: "pr_review_guide_source_series",
        reason: "Hourly review-guide retention joins terminal series to prune expired versions.",
    },
    PlanException {
        sql_contains: "UPDATE pr_review_guide_source_series SET readable_version_id = NULL",
        table: "pr_review_guide_source_series",
        reason: "Hourly review-guide retention clears dangling readable_version_id pointers.",
    },
    PlanException {
        sql_contains: "DELETE FROM pr_review_guide_attempts WHERE id IN (",
        table: "pr_review_guide_source_series",
        reason: "Hourly review-guide retention joins terminal series to prune expired attempts.",
    },
    PlanException {
        sql_contains: "DELETE FROM pr_review_guide_attempts WHERE status IN (",
        table: "pr_review_guide_source_series",
        reason: "Hourly review-guide retention ranks comparisons per series to prune surplus attempts.",
    },
    PlanException {
        sql_contains: "DELETE FROM pr_review_guide_attempts WHERE status IN (",
        table: "pr_review_guide_source_comparisons",
        reason: "Hourly review-guide retention ranks comparisons per series to prune surplus attempts.",
    },
    PlanException {
        sql_contains: "DELETE FROM pr_review_guide_attempts WHERE status IN (",
        table: "pr_review_guide_attempts",
        reason: "Hourly review-guide retention deletes unreferenced terminal attempts beyond recent_comparisons.",
    },
    PlanException {
        sql_contains: "DELETE FROM pr_review_guide_source_comparisons WHERE id IN (",
        table: "pr_review_guide_source_comparisons",
        reason: "Hourly review-guide retention deletes expired or surplus unreferenced comparisons.",
    },
    PlanException {
        sql_contains: "DELETE FROM pr_review_guide_source_comparisons WHERE id IN (",
        table: "pr_review_guide_source_series",
        reason: "Hourly review-guide retention joins series to evaluate comparison expiry and recency rank.",
    },
    PlanException {
        sql_contains: "UPDATE pr_review_guide_source_series SET selected_comparison_id = NULL",
        table: "pr_review_guide_source_series",
        reason: "Hourly review-guide retention clears dangling selected_comparison_id pointers.",
    },
    PlanException {
        sql_contains: "DELETE FROM pr_review_guide_source_series WHERE NOT EXISTS",
        table: "pr_review_guide_source_series",
        reason: "Hourly review-guide retention deletes empty series for terminal roots.",
    },
    PlanException {
        sql_contains: "SELECT id, kind, parent_task_id FROM tasks",
        table: "tasks",
        reason: "Runs once at engine startup to rebuild dependency cycle members.",
    },
    PlanException {
        sql_contains: "DISTINCT content_digest FROM work_attachments",
        table: "work_attachments",
        reason: "Runs once per hour in attachment retention to collect live content digests.",
    },
    PlanException {
        sql_contains: "FROM work_attachments a LEFT JOIN work_executions e",
        table: "work_attachments",
        reason: "Runs once per hour in attachment retention to enforce age and byte caps.",
    },
    PlanException {
        sql_contains: "INSERT OR IGNORE INTO coordinator_thread_requests",
        table: "coordinator_threads",
        reason: "Runs once per database inside settle_coordinator_threads conversion guard.",
    },
    PlanException {
        sql_contains: "INSERT OR IGNORE INTO coordinator_thread_requests",
        table: "coordinator_thread_links",
        reason: "Runs once per database inside settle_coordinator_threads conversion guard.",
    },
    PlanException {
        sql_contains: "FROM coordinator_thread_items i JOIN coordinator_threads t",
        table: "coordinator_threads",
        reason: "Runs during coordinator thread reconciliation; bounded by coordinator threads linked to work items.",
    },
    PlanException {
        sql_contains: "SELECT c.id, COALESCE(c.filed,-1)",
        table: "coordinator_threads",
        reason: "Runs on coordinator thread settle passes; evaluates non-manual threads for newly filed work.",
    },
    PlanException {
        sql_contains: "SELECT id FROM coordinator_threads WHERE status IN ('active','reported')",
        table: "coordinator_threads",
        reason: "Runs during coordinator thread merge; bounded to open active/reported threads.",
    },
    PlanException {
        sql_contains: "SELECT id FROM coordinator_threads WHERE title_source='seed'",
        table: "coordinator_threads",
        reason: "Runs during coordinator thread title follow-up; bounded to threads still carrying a seed title.",
    },
    PlanException {
        sql_contains: "WITH open AS ( SELECT t.id, t.status, t.reported_at",
        table: "coordinator_threads",
        reason: "Runs every 60s in thread lifecycle sweep; filters to open non-manual threads.",
    },
    PlanException {
        sql_contains: "WITH open AS ( SELECT t.id, t.status, t.reported_at",
        table: "coordinator_history_turns",
        reason: "Runs every 60s in thread lifecycle sweep; counts unrelated owner turns since open thread activity.",
    },
    PlanException {
        sql_contains: "WITH open AS ( SELECT t.id, t.status, t.reported_at",
        table: "coordinator_history_items",
        reason: "Runs every 60s in thread lifecycle sweep; checks operator role inside candidate turns.",
    },
    PlanException {
        sql_contains: "SELECT DISTINCT t.id FROM coordinator_threads t JOIN coordinator_thread_links l ON l.thread_id=t.id WHERE t.status='active' AND l.target_kind='subagent' ORDER BY t.id",
        table: "coordinator_threads",
        reason: "Runs at startup only (generation=None) in coordinator_thread_agent_evidence.",
    },
    PlanException {
        sql_contains: "SELECT DISTINCT t.id FROM coordinator_threads t JOIN coordinator_thread_links l ON l.thread_id=t.id WHERE t.status='active' AND l.target_kind='subagent' ORDER BY t.id",
        table: "coordinator_thread_links",
        reason: "Runs at startup only (generation=None) in coordinator_thread_agent_evidence.",
    },
    PlanException {
        sql_contains: "work_item_dependencies d JOIN tasks dep ON dep.id = d.dependent_id",
        table: "tasks",
        reason: "Runs during startup/sweep dependency check in workitems.rs; bounded by active dependency edges.",
    },
    PlanException {
        sql_contains: "SELECT e.id FROM tasks t JOIN work_executions e",
        table: "operator_questions",
        reason: "Runs during declared-incomplete sweep; bounded by active incomplete tasks.",
    },
    PlanException {
        sql_contains: "SELECT g.id FROM attention_groups g WHERE g.kind = 'question'",
        table: "attention_groups",
        reason: "Runs during question attention-group cleanup sweep; scans question groups.",
    },
    PlanException {
        sql_contains: "SELECT i.driver, i.worker_kind, i.failures",
        table: "post_start_pairs",
        reason: "Runs during post-start failure streak sweep; bounded by distinct (driver, worker_kind) failure pairs.",
    },
    PlanException {
        sql_contains: "SELECT i.id, i.approved_head_sha, i.decided_head_sha",
        table: "tasks",
        reason: "Runs during merge_request_ended reconciliation; bounded by open approved merge requests.",
    },
    PlanException {
        sql_contains: "SELECT id, cycle_root_id, base_sha",
        table: "pr_review_batches",
        reason: "Runs during light_review_fallback sweep; bounded by open review batches.",
    },
    PlanException {
        sql_contains: "SELECT o.work_item_id, root.pr_url, o.first_head FROM pr_family_outcomes",
        table: "tasks",
        reason: "Runs during family_outcomes sweep; bounded by unsettled PR family outcomes.",
    },
    PlanException {
        sql_contains: "SELECT p.pr_url, p.work_item_id, t.pr_head_observation_generation",
        table: "pr_draft_publications",
        reason: "Runs during draft_publication_watch sweep; bounded by pending draft publications.",
    },
    PlanException {
        sql_contains: "SELECT r.id, COALESCE(NULLIF(e.driver, ''), 'unknown')",
        table: "work_runs",
        reason: "Runs during terminal_run_closure sweep; bounded by unclosed terminal runs.",
    },
    PlanException {
        sql_contains: "FROM tasks t WHERE t.kind IN ('chore', 'project_task'",
        table: "pr_ci_continuations",
        reason: "Runs during output_types task listing sweep; joins active CI continuations.",
    },
    PlanException {
        sql_contains: "FROM pr_review_batch_members member JOIN pr_review_batches batch",
        table: "work_executions",
        reason: "Runs during review_batches sweep; joins active review batch members to executions.",
    },
    PlanException {
        sql_contains: "FROM progression_candidate_clauses",
        table: "dependency_cycle_members",
        reason: "View reads dependency_cycle_members, which holds only nodes currently participating in a cycle.",
    },
    PlanException {
        sql_contains: "WITH RECURSIVE walk(task_id, current_id, kind, parent_task_id, depth)",
        table: "tasks",
        reason: "Runs during pre_start_failure sweep; walks parent links for failing executions.",
    },
    PlanException {
        sql_contains: "UPDATE merge_preparations SET attempt_json =",
        table: "merge_preparations",
        reason: "Runs once at engine startup to mark interrupted merge preparations after restart.",
    },
];

/// Paths that must contribute at least one recorded SQL statement during the
/// guard run so an unexecuted branch cannot pass silently.
const REQUIRED_PATHS: &[(&str, &str)] = &[
    (
        "followup_candidate_groups",
        "FROM attention_groups g WHERE g.kind = 'followup'",
    ),
    ("followup_prior_payloads", "gatekeeper_followup_proposals_by_item_idx"),
    ("followup_resolved_since", "CAST(resolved_at AS INTEGER) >= ?1"),
    (
        "host_timing_missing_start_samples",
        "host_clock_samples_execution_session_trigger_idx",
    ),
    (
        "coordinator_agent_ids_by_generation",
        "l.target_id>=?1 AND l.target_id<?2",
    ),
    (
        "coordinator_agent_items_by_session",
        "coordinator_history_items_agent_session_idx",
    ),
    (
        "coordinator_work_reconciliation",
        "FROM coordinator_thread_links WHERE target_id IN",
    ),
    (
        "coordinator_thread_lifecycle_sweep",
        "WITH open AS ( SELECT t.id, t.status, t.reported_at",
    ),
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

    // Exercise the recurring/conditional paths directly on the running engine's
    // database so delayed-timer and row-state-gated branches are guaranteed to run.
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
    let _ = db.finish_coordinator_threads(1_760_000_002_000, &|_| None)?;
    drop(db);

    join.abort();
    let _ = join.await;

    let recorded = recorder.snapshot();
    drop(recorder);

    let missing_paths: Vec<&str> = REQUIRED_PATHS
        .iter()
        .filter(|(_, needle)| !recorded.iter().any(|rec| rec.sql.contains(needle)))
        .map(|(name, _)| *name)
        .collect();
    assert!(
        missing_paths.is_empty(),
        "expected required query paths to execute and record SQL (captured {} statements), missing: {missing_paths:?}",
        recorded.len()
    );

    let inspect = WorkDb::open_read_only(db_path)?;
    let conn = inspect.connect()?;
    let config = PlanCheckConfig {
        bounded_tables: BOUNDED_TABLES,
        live_subset_indexes: LIVE_SUBSET_INDEXES,
        allowlist: ALLOWED_SCANS,
    };
    let violations = check_query_plans(&conn, &recorded, &config);
    if !violations.is_empty() {
        let mut msg = format!(
            "Captured {} statements; found {} unindexed scan/bloom/automatic-index/explain violation(s):\n",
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
