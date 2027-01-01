//! Query-plan regression guard for engine startup sweeps and recurring queries.
//!
//! Starts the real engine (`boss_engine::app::serve`) under
//! [`StatementRecorder`] on a database seeded with 250 historical rows per core
//! table, derives the list of registered background sweeps directly from the
//! production wiring in `tools/boss/engine/app/src/app/server.rs` and
//! `tools/boss/engine/app/src/app/server/pr_recovery_sweeps.rs`, waits until
//! registered startup sweeps record SQL (instead of a fixed sleep), and
//! directly exercises the delayed/conditional follow-up, host-timing, and
//! coordinator-thread query paths.
//!
//! Checks `EXPLAIN QUERY PLAN` (including parameterized statements via
//! `raw_query`) for every distinct SQL statement recorded using
//! `boss_query_plan_guard::check_query_plans`. Fails on:
//! - full table scans, non-exempt index scans, Bloom filters, or `USING AUTOMATIC`
//!   indexes over tables not listed in [`BOUNDED_TABLES`] or [`ALLOWED_SCANS`],
//! - partial indexes not explicitly listed in [`LIVE_SUBSET_INDEXES`],
//! - unresolved scan targets,
//! - prepare/explain failures, and
//! - any registered production sweep that recorded no SQL statements and is not
//!   explicitly accounted for in [`EXEMPT_NON_FIRING_SWEEPS`].
//!
//! Note on coverage scope: background sweeps are tied directly to `server.rs`
//! and `pr_recovery_sweeps.rs` registration. RPC, hook, and worker-event
//! handlers that are not invoked by `serve` startup alone remain outside this
//! automated sweep run unless invoked explicitly below.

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
    LiveSubsetIndex {
        name: "idx_coord_threads_open_lifecycle",
        reason: "Contains only active/reported non-manual, non-ongoing-effort coordinator threads.",
    },
    LiveSubsetIndex {
        name: "coordinator_thread_notices_pending",
        reason: "WHERE item_uid IS NULL: undelivered coordinator thread notices only.",
    },
    LiveSubsetIndex {
        name: "deferred_scope_reviews_pending",
        reason: "WHERE verdict IS NULL: pending deferred-scope reviews only.",
    },
    LiveSubsetIndex {
        name: "execution_bookmarks_archive_cleanup_idx",
        reason: "WHERE archive_cleanup_pending = 1: executions awaiting bookmark cleanup only.",
    },
    LiveSubsetIndex {
        name: "execution_worker_stops_pending",
        reason: "WHERE completed = 0: pending worker-stop records only.",
    },
    LiveSubsetIndex {
        name: "fleet_episodes_review_queue",
        reason: "WHERE closed_at IS NULL: open fleet episodes awaiting review only.",
    },
    LiveSubsetIndex {
        name: "gatekeeper_events_one_active_per_item",
        reason: "WHERE state IN ('queued', 'evaluating'): active in-flight gatekeeper events only.",
    },
    LiveSubsetIndex {
        name: "github_merge_intents_active_work_item_idx",
        reason: "WHERE status = 'active': active GitHub merge intents only.",
    },
    LiveSubsetIndex {
        name: "merge_intents_active_idx",
        reason: "WHERE status = 'active': active merge intents only.",
    },
    LiveSubsetIndex {
        name: "operator_questions_one_open_per_item_kind",
        reason: "WHERE status = 'open': open operator questions only.",
    },
    LiveSubsetIndex {
        name: "spoke_assignments_open_idx",
        reason: "WHERE resolved_at_ms IS NULL: unresolved spoke assignments only.",
    },
    LiveSubsetIndex {
        name: "tasks_dispatch_failed_idx",
        reason: "WHERE dispatch_failed_reason IS NOT NULL: tasks currently in dispatch-failed hold only.",
    },
    LiveSubsetIndex {
        name: "tasks_merge_queue_live_idx",
        reason: "WHERE merge_queue_state IS NOT NULL AND status NOT IN ('done', 'archived') AND deleted_at IS NULL.",
    },
    LiveSubsetIndex {
        name: "tasks_open_idx",
        reason: "WHERE status NOT IN ('done', 'archived'): open/in-flight tasks only.",
    },
    LiveSubsetIndex {
        name: "tasks_open_pr_idx",
        reason: "WHERE status NOT IN ('done', 'archived') AND deleted_at IS NULL AND pr_url IS NOT NULL AND pr_url != ''.",
    },
    LiveSubsetIndex {
        name: "trunk_merge_intents_active_work_item_idx",
        reason: "WHERE status = 'active': active Trunk merge intents only.",
    },
    LiveSubsetIndex {
        name: "work_executions_in_flight_idx",
        reason: "WHERE status NOT IN terminal states AND cube_lease_id IS NOT NULL: live leased executions only.",
    },
    LiveSubsetIndex {
        name: "work_executions_preserved_commit_idx",
        reason: "WHERE preserved_commit_id IS NOT NULL: executions with an uncleaned preserved commit only.",
    },
    LiveSubsetIndex {
        name: "work_executions_terminal_lease_idx",
        reason: "WHERE cube_lease_id IS NOT NULL AND status IN terminal states: terminal executions still holding a lease.",
    },
    LiveSubsetIndex {
        name: "work_runs_ephemeral_transcript_idx",
        reason: "WHERE transcript_path points inside an ephemeral grok/codex home pending finalization.",
    },
    LiveSubsetIndex {
        name: "work_runs_execution_persona_lease",
        reason: "WHERE persona_lease_active = 1: active persona leases only.",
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
    PlanException {
        sql_contains: "SELECT provider_session_id FROM coordinator_history_sessions WHERE source_kind = 'chat_generation' AND provider_session_id IS NOT NULL",
        table: "coordinator_history_sessions",
        reason: "Runs during coordinator history retention/import; collects retained chat_generation provider session ids.",
    },
    // Hourly review-guide retention sweeps in review_guide_source_retention.rs.
    PlanException {
        sql_contains: "DELETE FROM pr_review_guide_attempts WHERE id IN (",
        table: "pr_review_guide_attempts",
        reason: "Runs hourly in review_guide_source_retention; deletes expired attempts for terminal roots.",
    },
    PlanException {
        sql_contains: "DELETE FROM pr_review_guide_attempts WHERE id IN (",
        table: "pr_review_guide_request_tokens",
        reason: "Runs hourly in review_guide_source_retention; checks token references before deleting expired attempts.",
    },
    PlanException {
        sql_contains: "DELETE FROM pr_review_guide_attempts WHERE status IN (",
        table: "pr_review_guide_request_tokens",
        reason: "Runs hourly in review_guide_source_retention; checks token references before pruning surplus attempts.",
    },
    PlanException {
        sql_contains: "DELETE FROM pr_review_guide_versions WHERE id IN (",
        table: "pr_review_guide_versions",
        reason: "Runs hourly in review_guide_source_retention; deletes expired versions for terminal roots.",
    },
    PlanException {
        sql_contains: "DELETE FROM pr_review_guide_versions WHERE id IN (",
        table: "pr_review_guide_attempts",
        reason: "Runs hourly in review_guide_source_retention; checks live attempt references before deleting versions.",
    },
    PlanException {
        sql_contains: "SELECT packet_path FROM pr_review_guide_source_comparisons WHERE packet_path IS NOT NULL AND packet_path != ''",
        table: "pr_review_guide_source_comparisons",
        reason: "Runs hourly in execution_retention_sweep; collects live packet paths to avoid deleting referenced files.",
    },
    // Hourly worker-proposal retention and expiry sweeps in proposals.rs.
    PlanException {
        sql_contains: "DELETE FROM worker_proposals WHERE state IN ('applied', 'rejected', 'superseded', 'expired')",
        table: "pr_review_batch_members",
        reason: "Runs hourly in proposal_expiry_sweep; checks FK references before deleting expired proposals.",
    },
    PlanException {
        sql_contains: "DELETE FROM worker_proposals WHERE state IN ('applied', 'rejected', 'superseded', 'expired')",
        table: "attentions",
        reason: "Runs hourly in proposal_expiry_sweep; checks FK references before deleting expired proposals.",
    },
    PlanException {
        sql_contains: "DELETE FROM worker_proposals WHERE state IN ('applied', 'rejected', 'superseded', 'expired')",
        table: "operator_questions",
        reason: "Runs hourly in proposal_expiry_sweep; checks FK references before deleting expired proposals.",
    },
    PlanException {
        sql_contains: "DELETE FROM worker_proposals WHERE state IN ('applied', 'rejected', 'superseded', 'expired')",
        table: "progression_actions",
        reason: "Runs hourly in proposal_expiry_sweep; checks FK references before deleting expired proposals.",
    },
    PlanException {
        sql_contains: "DELETE FROM worker_proposals WHERE state IN ('applied', 'rejected', 'superseded', 'expired')",
        table: "pr_review_finding_dispositions",
        reason: "Runs hourly in proposal_expiry_sweep; checks FK references before deleting expired proposals.",
    },
    PlanException {
        sql_contains: "UPDATE worker_proposals SET state = 'expired'",
        table: "work_executions",
        reason: "Runs hourly in proposal_expiry_sweep; expires pending proposals whose execution reached a terminal state.",
    },
    // Startup-only progression calibration queries in progression_calibration.rs.
    PlanException {
        sql_contains: "FROM operator_questions WHERE status='answered' AND CAST(created_at AS INTEGER)",
        table: "operator_questions",
        reason: "Runs once at startup in progression_calibration; bounded by calibration lookback window.",
    },
    PlanException {
        sql_contains: "FROM operator_questions q LEFT JOIN work_executions e ON e.id=q.execution_id",
        table: "operator_questions",
        reason: "Runs once at startup in progression_calibration; bounded by calibration lookback window.",
    },
    PlanException {
        sql_contains: "FROM tasks t JOIN task_status_audit a ON a.work_item_id=t.id",
        table: "tasks",
        reason: "Runs once at startup in progression_calibration; scans progression-created tasks.",
    },
    PlanException {
        sql_contains: "FROM work_executions x JOIN metadata m ON m.key='progression.fingerprint.' || x.id",
        table: "work_executions",
        reason: "Runs once at startup in progression_calibration; scans progression executions with fingerprints.",
    },
    PlanException {
        sql_contains: "WITH attempts AS ( SELECT work_item_id, CAST(created_at AS INTEGER) AS stamp FROM ci_remediations",
        table: "ci_remediations",
        reason: "Runs once at startup in progression_calibration; bounded by calibration lookback window.",
    },
    PlanException {
        sql_contains: "WITH attempts AS ( SELECT work_item_id, CAST(created_at AS INTEGER) AS stamp FROM ci_remediations",
        table: "conflict_resolutions",
        reason: "Runs once at startup in progression_calibration; bounded by calibration lookback window.",
    },
    PlanException {
        sql_contains: "WITH steps AS ( SELECT work_item_id, head_sha_at_trigger AS head",
        table: "ci_remediations",
        reason: "Runs once at startup in progression_calibration; bounded by calibration lookback window.",
    },
    PlanException {
        sql_contains: "WITH steps AS ( SELECT work_item_id, head_sha_at_trigger AS head",
        table: "work_executions",
        reason: "Runs once at startup in progression_calibration; checks overlapping executions in calibration window.",
    },
    PlanException {
        sql_contains: "WITH writes AS ( SELECT DISTINCT CAST(changed_at AS INTEGER) AS stamp FROM task_status_audit",
        table: "task_status_audit",
        reason: "Runs once at startup in progression_calibration; bounded by calibration lookback window.",
    },
    // Startup/hourly retention and maintenance scans.
    PlanException {
        sql_contains: "UPDATE worker_launch_evidence SET prompt = NULL, prompt_pruned_at = ?2",
        table: "worker_launch_evidence",
        reason: "Runs hourly in execution_retention_sweep; prunes expired launch prompts.",
    },
    PlanException {
        sql_contains: "UPDATE planner_runs SET outcome = ?1, result_summary = ?2, updated_at = ?3 WHERE outcome = ?4",
        table: "planner_runs",
        reason: "Runs once at engine startup to close interrupted planner runs.",
    },
    PlanException {
        sql_contains: "SELECT dependent_id, prerequisite_id FROM work_item_dependencies WHERE relation = ?1",
        table: "work_item_dependencies",
        reason: "Runs once at engine startup in schema_init to rebuild dependency cycle members.",
    },
    // Scoped periodic/startup sweeps with bounded active sets.
    PlanException {
        sql_contains: "SELECT DISTINCT work_item_id FROM candidate_origins WHERE source_key LIKE 'deferred-scope:%'",
        table: "candidate_origins",
        reason: "Runs during deferred_scope_tracking startup/sweep; scans candidate_origins for deferred-scope keys.",
    },
    PlanException {
        sql_contains: "SELECT r.task_id FROM deferred_scope_reviews r CROSS JOIN tasks t ON t.id = r.task_id WHERE r.verdict = 'RAISE'",
        table: "deferred_scope_reviews",
        reason: "Runs during deferred_scope_triage sweep; bounded to RAISE reviews awaiting owner decision.",
    },
    PlanException {
        sql_contains: "SELECT r.task_id, r.attempts, origin.pr_url IS NULL AND origin.status IN ('done', 'archived')",
        table: "gatekeeper_events",
        reason: "Runs during deferred_scope_triage sweep; uses gatekeeper_deferred_scope_active index.",
    },
    PlanException {
        sql_contains: "SELECT EXISTS(SELECT 1 FROM merge_intents WHERE traced_at IS NULL AND status != 'active')",
        table: "merge_intents",
        reason: "Runs during merge_intent audit sweep; uses merge_intents_untraced_idx partial index.",
    },
    PlanException {
        sql_contains: "SELECT EXISTS(SELECT 1 FROM spoke_assignments WHERE host_id = ?1)",
        table: "spoke_assignments",
        reason: "Runs during spoke_hub startup/host checks; bounded by spoke assignment rows for host.",
    },
    PlanException {
        sql_contains: "SELECT c.id FROM ci_remediations c JOIN work_executions e ON e.id = ?1",
        table: "ci_remediations",
        reason: "Runs on execution lookup; filters by execution_id primary key first (tiny seed table showed SCAN).",
    },
    PlanException {
        sql_contains: "SELECT a.id, s.root_task_id, s.canonical_pr_url FROM pr_review_guide_attempts a JOIN pr_review_guide_source_series s",
        table: "tasks",
        reason: "Runs in review_guide_jobs sweep; uses tasks_pr_url_idx for live review guide attempts.",
    },
    PlanException {
        sql_contains: "SELECT t.id, t.product_id, i.pr_url FROM github_merge_intents i INNER JOIN tasks t ON t.id = i.work_item_id WHERE i.status = ?1",
        table: "github_merge_intents",
        reason: "Runs in merge_conflict_merging sweep; bounded to active merge intents (seed table is empty).",
    },
    PlanException {
        sql_contains: "FROM run_provider_requests",
        table: "run_provider_requests",
        reason: "Runs in driver_exhaustion sweep; bounded to recent provider request rows (seed table is empty).",
    },
    PlanException {
        sql_contains: "FROM work_runs wr",
        table: "work_executions",
        reason: "Runs in driver_exhaustion sweep; bounded to recent active/failing runs (seed table is empty).",
    },
    PlanException {
        sql_contains: "FROM work_runs wr",
        table: "work_runs",
        reason: "Runs in driver_exhaustion sweep; primary-key join against recent runs (seed table is empty).",
    },
    PlanException {
        sql_contains: "WITH RECURSIVE family(id) AS ( SELECT ?1 UNION SELECT t.id FROM tasks t JOIN family f ON t.parent_task_id = f.id",
        table: "tasks",
        reason: "Runs in route_shadow lookup; walks revision children for a single task id.",
    },
    PlanException {
        sql_contains: "WITH RECURSIVE lineage(published, ancestor, depth) AS ( SELECT eb.execution_id, eb.recovered_from, 1",
        table: "execution_bookmarks",
        reason: "Runs in preserved_cleanup sweep; uses covering index execution_bookmarks_recovered_from_idx.",
    },
    PlanException {
        sql_contains: "WITH shared_prs(pr_url) AS ( SELECT pr_url FROM tasks INDEXED BY tasks_pr_url_live_non_revision_idx",
        table: "tasks",
        reason: "Runs in pr_binding repair sweep; scans non-revision live PR tasks via tasks_pr_url_live_non_revision_idx and tasks_origin_pr_url_idx.",
    },
    PlanException {
        sql_contains: "FROM attention_groups",
        table: "attention_groups",
        reason: "Runs in execution cleanup; tiny/empty seed table causes SQLite to choose SCAN.",
    },
    PlanException {
        sql_contains: "FROM work_comments",
        table: "work_comments",
        reason: "Runs on comment lookup; empty seed table causes SQLite to choose SCAN.",
    },
    PlanException {
        sql_contains: "FROM pr_review_guide_attempts",
        table: "pr_review_guide_attempts",
        reason: "Runs in review_guide_jobs/recovery sweeps; bounded to pending/in-flight review guide attempts (empty seed table).",
    },
    PlanException {
        sql_contains: "SELECT EXISTS(SELECT 1 FROM coordinator_thread_links WHERE target_id IN (SELECT value FROM json_each(?1)))",
        table: "coordinator_history_turns",
        reason: "Runs on work-change reconciliation; latent-filing branch only executes when an open operator question exists for the item.",
    },
    PlanException {
        sql_contains: "FROM planner_runs WHERE outcome = ?1",
        table: "planner_runs",
        reason: "Runs once at engine startup to list interrupted planner runs.",
    },
    PlanException {
        sql_contains: "SELECT mi.work_item_id, t.product_id, mi.pr_url FROM merge_intents mi JOIN tasks t",
        table: "tasks",
        reason: "Runs in merge_intent sweep; joins active merge_intents against tasks using tasks_pr_url_idx.",
    },
    PlanException {
        sql_contains: "FROM work_executions we CROSS JOIN work_runs wr ON wr.execution_id = we.id WHERE we.driver = ?2",
        table: "work_executions",
        reason: "Runs once at startup in driver_exhaustion ledger backfill for bedrock monthly usage.",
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
         FROM s;
         WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 250)
         INSERT INTO coordinator_threads(id, primary_product_id, product_source, title, title_source, status, creation_trigger, created_at, updated_at, last_activity_at, reported_at)
         SELECT printf('thr_hist_%03d', n), '{pid}', 'explicit', printf('Historical thread %d', n), 'manual', 'resolved', 'work_item',
                1760000000000 + n, 1760000000000 + n, 1760000000000 + n, 1760000000000 + n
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
    conn.execute_batch(
        "PRAGMA synchronous = OFF;
         WITH RECURSIVE s(n) AS (SELECT 2 UNION ALL SELECT n + 1 FROM s WHERE n <= 250)
         INSERT INTO coordinator_history_turns(turn_uid, session_id, turn_seq, product_source, started_at, ended_at)
         SELECT printf('gen:guard1:turn:%03d', n), 'gen:guard1', n, 'unscoped',
                1760000000000 + n * 1000, 1760000000500 + n * 1000
         FROM s;
         WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 250)
         INSERT INTO coordinator_thread_links(thread_id, target_kind, target_id, created_at)
         SELECT printf('thr_hist_%03d', n), 'work_item', printf('task_guard_%03d', n), 1760000000000 + n
         FROM s;
         ANALYZE;",
    )?;
    Ok(())
}

/// Production sweep modules registered in `server.rs` /
/// `pr_recovery_sweeps.rs` that intentionally do not execute SQLite statements
/// during an isolated engine startup pass (for example, OS/cube-only monitors,
/// delayed whole-file backups, or event-gated sweeps with no pending events).
const EXEMPT_NON_FIRING_SWEEPS: &[(&str, &str)] = &[
    (
        "cube_lease_heartbeat",
        "Heartbeats live cube leases via cube CLI, not SQLite.",
    ),
    ("database_backup", "Delayed whole-file SQLite backup snapshot."),
    (
        "ladder_lease_heartbeat",
        "Heartbeats ladder leases via cube CLI, not SQLite.",
    ),
    (
        "syspolicyd_monitor",
        "Samples macOS syspolicyd health metrics, not SQLite.",
    ),
    (
        "remote_lease_reconcile",
        "Reconciles remote leases when remote hosts exist.",
    ),
    (
        "external_tracker",
        "Runs only when external tracker integrations are configured.",
    ),
    (
        "dead_pid_sweep",
        "Uses sweep_loop::spawn_sweep_loop so attribution records sweep_loop.rs; SQL executes on startup.",
    ),
    (
        "envelope_watch",
        "Uses sweep_loop::spawn_sweep_loop so attribution records sweep_loop.rs; SQL executes on startup.",
    ),
    (
        "husk_pane_sweep",
        "Uses sweep_loop::spawn_sweep_loop so attribution records sweep_loop.rs; SQL executes on startup.",
    ),
    (
        "run_budget_watch",
        "Uses sweep_loop::spawn_sweep_loop so attribution records sweep_loop.rs; SQL executes on startup.",
    ),
    (
        "stale_worker_sweep",
        "Uses sweep_loop::spawn_sweep_loop so attribution records sweep_loop.rs; SQL executes on startup.",
    ),
    (
        "dispatch_stall_escalation",
        "Sleeps initial interval before first pass.",
    ),
    ("legacy_store_cleanup", "Sleeps STARTUP_DELAY before first pass."),
    ("automation_scheduler", "No-op until scheduled automations exist."),
    ("host_reconcile", "Runs on HostDisabled event or interval tick."),
    ("stranded_answering_sweep", "Waits on interval or answering event."),
    ("transient_recovery", "Runs on transient failure events."),
];

fn registered_sweep_modules() -> Result<Vec<String>> {
    use std::collections::BTreeSet;
    let rel_paths = [
        "tools/boss/engine/app/src/app/server.rs",
        "tools/boss/engine/app/src/app/server/pr_recovery_sweeps.rs",
    ];
    let runfiles_root = std::env::var_os("TEST_SRCDIR")
        .map(std::path::PathBuf::from)
        .map(|d| d.join(std::env::var("TEST_WORKSPACE").unwrap_or_else(|_| "_main".to_owned())));
    let mut modules = BTreeSet::new();
    for rel in rel_paths {
        let candidate = runfiles_root
            .as_ref()
            .map(|root| root.join(rel))
            .filter(|p| p.exists())
            .unwrap_or_else(|| std::path::PathBuf::from(rel));
        let text = std::fs::read_to_string(&candidate)
            .map_err(|err| anyhow::anyhow!("read registered sweeps from {}: {err}", candidate.display()))?;
        for line in text.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            for segment in trimmed.split("boss_engine_runtime::").skip(1) {
                let Some(rest) = segment
                    .split("::spawn_loop")
                    .next()
                    .filter(|head| head.len() < segment.len())
                    .or_else(|| {
                        segment
                            .split("::spawn_event_subscriber")
                            .next()
                            .filter(|head| head.len() < segment.len())
                    })
                else {
                    continue;
                };
                // Take the top-level module name (e.g. `external_tracker` from `external_tracker::reconcile`).
                let module = rest.split("::").next().unwrap_or(rest).trim();
                if !module.is_empty() && module.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    modules.insert(module.to_owned());
                }
            }
        }
    }
    anyhow::ensure!(
        !modules.is_empty(),
        "parsed zero registered sweeps from server.rs / pr_recovery_sweeps.rs"
    );
    Ok(modules.into_iter().collect())
}

fn sweep_recorded_sql(seen_attributions: &[String], module: &str) -> bool {
    let file_needle = format!("/{module}.rs");
    let dir_needle = format!("/{module}/");
    seen_attributions
        .iter()
        .any(|attr| attr.contains(&file_needle) || attr.contains(&dir_needle))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn repeated_engine_queries_do_not_scan_unbounded_tables() -> Result<()> {
    let registered_sweeps = registered_sweep_modules()?;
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

    // Poll until every non-exempt production sweep registered in server.rs /
    // pr_recovery_sweeps.rs has executed its startup pass and recorded SQL,
    // instead of relying on an arbitrary wall-clock sleep.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let expected_sweeps: Vec<&str> = registered_sweeps
        .iter()
        .map(String::as_str)
        .filter(|m| !EXEMPT_NON_FIRING_SWEEPS.iter().any(|(name, _)| name == m))
        .collect();
    loop {
        let attrs = recorder.seen_attributions();
        if expected_sweeps.iter().all(|m| sweep_recorded_sql(&attrs, m)) {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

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
    let seen_attributions = recorder.seen_attributions();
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

    let missing_sweeps: Vec<&str> = expected_sweeps
        .iter()
        .copied()
        .filter(|m| !sweep_recorded_sql(&seen_attributions, m))
        .collect();
    assert!(
        missing_sweeps.is_empty(),
        "registered production sweeps in server.rs / pr_recovery_sweeps.rs recorded no SQL (captured {} statements, {} attributions): {missing_sweeps:?}\n\
         Either exercise the sweep on startup or add an explicit reason to EXEMPT_NON_FIRING_SWEEPS.",
        recorded.len(),
        seen_attributions.len()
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
