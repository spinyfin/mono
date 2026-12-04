use super::*;
mod coordinator_threads_tests;
mod failed_conflict_badge_tests;
mod merge_ended_revision_tests;
mod merge_evidence_tests;
mod parent_revision_reconcile_tests;

use crate::test_support::*;
/// Returns the `:memory:` sentinel so `WorkDb::open` allocates a
/// per-test named shared-cache in-memory database. Each call to
/// `WorkDb::open(PathBuf::from(":memory:"))` gets a unique database;
/// the `label` parameter is kept for call-site readability only.
fn temp_db_path(_label: &str) -> PathBuf {
    PathBuf::from(":memory:")
}

/// Returns a real on-disk temp path. Use this only for tests that
/// open a raw `rusqlite::Connection` alongside the `WorkDb` (e.g.
/// schema-migration tests that pre-populate a legacy schema and then
/// re-open via `WorkDb::open`). All other tests should use
/// `temp_db_path` so the database stays in RAM.
///
/// A fresh path opened with `WorkDb::open` is seeded from the migrated test
/// template. Opening an existing file runs startup, including the migration
/// ledger check; migration tests must populate that file before opening it.
///
/// The returned `TempDir` must be kept alive for as long as the path
/// is in use — dropping it deletes the backing file.
fn disk_db_path(label: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::TempDir::new().unwrap();
    let file = format!("boss-{label}-{}.sqlite3", next_id("test"));
    let path = dir.path().join(file);
    (dir, path)
}

/// Project creation auto-spawns a `kind = 'design'` task, which
/// otherwise sits at the head of the project's task chain and
/// holds the dispatcher's `ready` slot. Most legacy tests pre-date
/// the design task and want to test the project_task ordering in
/// isolation, so they call this helper to mark the design as
/// already done — the rest of the chain then behaves exactly as it
/// did before.
fn complete_design_for_project(db: &WorkDb, project_id: &str) {
    let project = db.get_project(project_id).unwrap();
    let tasks = db
        .list_tasks(&project.product_id, Some(project_id), None, false)
        .unwrap();
    let design = tasks
        .iter()
        .find(|t| t.kind == TaskKind::Design)
        .expect("project should have an auto-created design task");
    db.update_work_item(
        &design.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
}

/// Helper: create a product (optionally with a worker branch prefix),
/// a project, a task, and an execution under it. Returns the stored
/// product and execution so prefix denormalisation can be asserted.
#[cfg(test)]
fn product_task_execution_with_prefix(db: &WorkDb, worker_branch_prefix: Option<&str>) -> (Product, WorkExecution) {
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("Prefix Co")
                .description("desc")
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .maybe_worker_branch_prefix(worker_branch_prefix.map(str::to_owned))
                .build(),
        )
        .unwrap();
    let project = db
        .create_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "P".to_owned(),
            description: None,
            goal: None,
            autostart: true,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let task = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product.id.clone())
                .project_id(project.id.clone())
                .name("T")
                .build(),
        )
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(task.id.clone())
                .kind(ExecutionKind::TaskImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    (product, execution)
}

// ── WorkDb external-ref method tests ─────────────────────────────────

/// Helper: create a product and a chore in a fresh in-memory db.
/// Returns `(db, product_id, chore_id)`.
fn setup_product_and_chore() -> (WorkDb, String, String) {
    let db = WorkDb::open(PathBuf::from(":memory:")).unwrap();
    let product = create_test_product_named(&db, "TestProduct");
    let chore = create_test_chore(&db, product.id.clone(), "Fix thing");
    (db, product.id, chore.id)
}

/// Stand up a fresh product + project against `path` so the
/// design-doc pointer tests don't all open-code the same
/// boilerplate. Returns the project id; the product's repo URL
/// is the standard `mono` git@ form the rest of the suite uses.
fn seed_project_for_design_doc(db: &WorkDb) -> (Product, Project) {
    let product = create_test_product(db);
    let project = db
        .create_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "Project design doc pointer".to_owned(),
            description: None,
            goal: None,
            autostart: true,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    (product, project)
}

/// Stand up a product + a project-less investigation task so the
/// per-task doc-pointer tests don't open-code the boilerplate. The
/// product carries the standard `mono` repo so doc resolution has a
/// repo to fall back to and classifies `SameProduct`.
fn seed_investigation_for_doc(db: &WorkDb) -> (Product, Task) {
    let product = create_test_product(db);
    let investigation = db
        .create_investigation(
            boss_protocol::CreateInvestigationInput::builder()
                .product_id(product.id.clone())
                .name("Investigate the thing")
                .build(),
        )
        .unwrap();
    (product, investigation)
}

/// Seed a live work item of `kind` on `product`. Inserts a chore and
/// rewrites `tasks.kind` when needed: the per-task doc pointer does not
/// require a project, and rewriting the column covers [`TaskKind::ALL`]
/// without hitting revision-parent / postmortem gates.
fn seed_work_item_of_kind(db: &WorkDb, product: &Product, kind: &TaskKind) -> Task {
    let task = create_test_chore(db, product.id.clone(), format!("doc-item-{kind}"));
    if *kind != TaskKind::Chore {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET kind = ?1 WHERE id = ?2",
            params![kind.as_str(), task.id],
        )
        .unwrap();
    }
    match db.get_work_item(&task.id).unwrap() {
        WorkItem::Task(t) | WorkItem::Chore(t) => t,
        other => panic!("expected leaf work item for kind {kind}, got {other:?}"),
    }
}

/// Convenience: rebuild a `set_project_design_doc` input with
/// just the project id and path filled in. Most pointer tests
/// only care about the path; defaulting the rest keeps signal
/// high.
fn set_design_doc_input(project_id: &str, path: &str) -> SetProjectDesignDocInput {
    SetProjectDesignDocInput {
        project_id: project_id.to_owned(),
        design_doc_repo_remote_url: None,
        design_doc_branch: None,
        design_doc_path: Some(path.to_owned()),
        unset: false,
    }
}

/// Helper: stand up an execution attached to the given project so
/// the conflict-surfacing test has a foreign key it can attach
/// the attention item to.
fn seed_execution_for(db: &WorkDb, product_id: &str, project_id: &str) -> WorkExecution {
    let task = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product_id)
                .project_id(project_id)
                .name("Schema")
                .build(),
        )
        .unwrap();
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(task.id)
            .kind(ExecutionKind::TaskImplementation)
            .status(ExecutionStatus::Ready)
            .build(),
    )
    .unwrap()
}

/// Shared scaffold for the `resolve_repo_for_work_item` tests: a
/// product (with `product_repo`) carrying a project + one task
/// whose own `repo_remote_url` is left `NULL`. Tests plant the
/// override they want via `set_task_repo` and then exercise the
/// helper.
fn make_resolve_scaffold(
    label: &str,
    product_repo: Option<&str>,
) -> (tempfile::TempDir, PathBuf, WorkDb, String, String) {
    // disk_db_path so that resolve_repo_errors_when_parent_product_is_missing
    // can open a second raw connection to the same database file.
    let (dir, path) = disk_db_path(label);
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", product_repo);
    let project = db
        .create_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "Project".to_owned(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    // When the product has no repo, `create_task` now rejects a
    // None override (multi-repo products require a row-level repo).
    // These resolver tests need to probe pre-existing legacy rows
    // that have both task and product repo = NULL, so we bypass the
    // creation-time validation and insert directly via SQL.
    let task_id = if product_repo.is_none() {
        let conn = db.connect().unwrap();
        let id = next_id("task");
        let now = now_string();
        conn.execute(
                "INSERT INTO tasks (id, product_id, project_id, kind, name, description, status, ordinal, pr_url, deleted_at, created_at, updated_at, autostart, priority, created_via)
                 VALUES (?1, ?2, ?3, 'project_task', 'Task', '', 'todo', 1, NULL, NULL, ?4, ?4, 0, 'medium', 'test')",
                params![id, product.id, project.id, now],
            ).unwrap();
        id
    } else {
        db.create_task(
            CreateTaskInput::builder()
                .product_id(product.id.clone())
                .project_id(project.id.clone())
                .name("Task")
                .autostart(false)
                .build(),
        )
        .unwrap()
        .id
    };
    (dir, path, db, product.id, task_id)
}

/// Resolver tests plant the override directly via SQL so they can
/// probe arbitrary combinations (including legacy rows that violate
/// the new invariant). Using `db.connect()` keeps the WAL /
/// busy-timeout pragmas consistent with the helper's read path.
fn set_task_repo(db: &WorkDb, task_id: &str, value: Option<&str>) {
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET repo_remote_url = ?2 WHERE id = ?1",
        params![task_id, value],
    )
    .unwrap();
}

// ── Bug A: double-spawn guard ───────────────────────────────────────────

fn make_waiting_human_chore(db: &WorkDb, label: &str) -> (String, String, String) {
    let product = create_test_product_with_repo(db, &format!("Prod-{label}"), Some("git@github.com:foo/bar.git"));
    let chore = create_test_chore_manual(db, product.id.clone(), format!("Chore-{label}"));
    let exec = request_manual_execution(db, chore.id.clone());
    let (exec, run) = db
        .start_execution_run(&exec.id, "agent-1", "repo-1", "lease-1", "ws-1", "/workspaces/ws-1")
        .unwrap();
    db.finish_execution_run(
        FinishExecutionRunInput::builder()
            .execution_id(&exec.id)
            .run_id(&run.id)
            .execution_status(ExecutionStatus::WaitingHuman)
            .run_status("completed")
            .build(),
    )
    .unwrap();
    (product.id, chore.id, exec.id)
}

// ── Bug B: late PR detection ────────────────────────────────────────────

fn make_abandoned_chore_with_workspace(db: &WorkDb, label: &str) -> (String, String, String) {
    let (product_id, chore_id, exec_id) = make_waiting_human_chore(db, label);
    // Simulate the orphan sweep abandoning exec_a.
    db.mark_execution_redundant(&exec_id).unwrap();
    (product_id, chore_id, exec_id)
}

// ── Revision tasks Phase 1: schema + chain_root ────────────────────────

/// Helper: create a minimal product for revision tests.
fn make_revision_product(db: &WorkDb, label: &str) -> String {
    create_test_product_named(db, &format!("Boss-{label}")).id
}

/// Helper: create a chore (non-revision root) and return its id.
fn make_chore_root(db: &WorkDb, product_id: &str, label: &str) -> String {
    create_test_chore_manual(db, product_id, format!("Root chore {label}")).id
}

/// Helper: directly INSERT a revision task row (kind = 'revision') with
/// the given parent_task_id. Phase 2 will add `insert_revision_in_tx`;
/// for Phase 1 tests we bypass the API to keep the test self-contained.
fn insert_revision_row(db: &WorkDb, product_id: &str, parent_task_id: &str) -> String {
    let conn = db.connect().unwrap();
    let id = next_id("task");
    let now = now_string();
    conn.execute(
        "INSERT INTO tasks (id, product_id, kind, name, description, status, created_at, updated_at, parent_task_id)
             VALUES (?1, ?2, 'revision', 'Test revision', '', 'todo', ?3, ?3, ?4)",
        rusqlite::params![id, product_id, now, parent_task_id],
    )
    .unwrap();
    id
}

// ── Revision tasks Phase 2: CLI create-revision gate + insert ──────────

/// Helper: create a chore and set its pr_url (to simulate "in review").
fn make_in_review_chore(db: &WorkDb, product_id: &str, pr_url: &str) -> String {
    let chore = create_test_chore_manual(db, product_id, "Chore for revision tests");
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
        rusqlite::params![chore.id, pr_url],
    )
    .unwrap();
    chore.id
}

/// Helper: create a chore whose status is `done` (simulates merged PR).
fn make_done_chore(db: &WorkDb, product_id: &str, pr_url: &str) -> String {
    let id = make_in_review_chore(db, product_id, pr_url);
    let conn = db.connect().unwrap();
    conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", rusqlite::params![id])
        .unwrap();
    id
}

/// Helper: build a minimal `CreateRevisionInput` for the given parent id.
fn revision_input(parent_id: &str) -> CreateRevisionInput {
    CreateRevisionInput::builder()
        .parent_task_id(parent_id)
        .description("test revision ask")
        .build()
}

/// Insert a `kind=revision` task linked to a CI-fix attempt. Mirrors what
/// `ci_watch` produces for a CI remediation: `created_via =
/// "ci-fix:<ci_remediations.id>"`, parent = the chore, and (as in the
/// steady-state loop) the row already flipped to `active`.
fn insert_ci_fix_revision_row(db: &WorkDb, product_id: &str, parent_task_id: &str, rem_id: &str) -> String {
    let conn = db.connect().unwrap();
    let id = next_id("task");
    let now = now_string();
    let created_via = format!("{CREATED_VIA_CI_FIX_PREFIX}{rem_id}");
    conn.execute(
        "INSERT INTO tasks (id, product_id, kind, name, description, status, created_at, updated_at, autostart, created_via, parent_task_id)
         VALUES (?1, ?2, 'revision', 'Fix failing CI on PR', '', 'active', ?3, ?3, 0, ?4, ?5)",
        rusqlite::params![id, product_id, now, created_via, parent_task_id],
    )
    .unwrap();
    id
}

/// Insert a `kind=revision` task linked to a merge-conflict attempt.
/// Mirrors what `conflict_watch::maybe_spawn_conflict_revision` produces:
/// `created_via = "merge-conflict:<crz_id>"`, parent = the chore, and (as
/// in the steady-state loop) the row already flipped to `active`.
fn insert_conflict_revision_row(db: &WorkDb, product_id: &str, parent_task_id: &str, crz_id: &str) -> String {
    let conn = db.connect().unwrap();
    let id = next_id("task");
    let now = now_string();
    let created_via = format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}{crz_id}");
    conn.execute(
        "INSERT INTO tasks (id, product_id, kind, name, description, status, created_at, updated_at, autostart, created_via, parent_task_id)
         VALUES (?1, ?2, 'revision', 'Resolve merge conflict against main', '', 'active', ?3, ?3, 0, ?4, ?5)",
        rusqlite::params![id, product_id, now, created_via, parent_task_id],
    )
    .unwrap();
    id
}

/// Insert a `pending` CI remediation attempt linked to `chore_id`, and a
/// `ci-fix:<id>` revision task parented to it. Returns `(rem_id, revision_id)`.
fn setup_ci_fix_revision(
    db: &WorkDb,
    product_id: &str,
    chore_id: &str,
    pr_url: &str,
    pr_number: i64,
) -> (String, String) {
    let rem = db
        .insert_ci_remediation(CiRemediationInsertInput {
            product_id: product_id.to_owned(),
            work_item_id: chore_id.to_owned(),
            pr_url: pr_url.to_owned(),
            pr_number,
            head_branch: "feature".into(),
            head_sha_at_trigger: "head-1".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: "[]".into(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .unwrap();
    let revision_id = insert_ci_fix_revision_row(db, product_id, chore_id, &rem.id);
    db.set_ci_remediation_revision_task_id(&rem.id, &revision_id).unwrap();
    (rem.id, revision_id)
}

/// (id, status) of every execution bound to `work_item_id`, oldest first.
fn executions_for(db: &WorkDb, work_item_id: &str) -> Vec<(String, String)> {
    let conn = db.connect().unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT id, status FROM work_executions
             WHERE work_item_id = ?1 ORDER BY created_at ASC, id ASC",
        )
        .unwrap();
    let rows = stmt
        .query_map(rusqlite::params![work_item_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .unwrap();
    rows.map(Result::unwrap).collect()
}

fn task_status(db: &WorkDb, task_id: &str) -> String {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT status FROM tasks WHERE id = ?1",
            rusqlite::params![task_id],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
}

// ── attach_revision_projections ─────────────────────────────────────────

/// Build a minimal Task with enough fields for `attach_revision_projections`.
fn make_bare_task(id: &str, kind: &str, parent: Option<&str>, pr: Option<&str>, ts: &str) -> Task {
    Task {
        operator_question: None,
        id: id.to_owned(),
        short_id: None,
        product_id: "p".to_owned(),
        project_id: None,
        kind: kind.parse().expect("invalid task kind in make_bare_task"),
        name: "n".to_owned(),
        description: "d".to_owned(),
        status: TaskStatus::Todo,
        ordinal: None,
        pr_url: pr.map(str::to_owned),
        deleted_at: None,
        created_at: ts.to_owned(),
        updated_at: ts.to_owned(),
        autostart: true,
        design_reasoning_effort_xhigh: false,
        critical_set_by: None,
        critical_set_at: None,
        parked_at: None,
        parked_by: None,
        parked_reason: None,
        parked_via: None,
        deferred: false,
        human_driven: false,
        completion_summary: None,
        last_status_actor: "human".to_owned(),
        priority: "medium".to_owned(),
        created_via: "cli".to_owned(),
        repo_remote_url: None,
        archived_by: None,
        archived_at: None,
        archived_reason: None,
        blocked_reason: None,
        blocked_attempt_id: None,
        blocked_detail: None,
        blocked_signals: vec![],
        effort_level: None,
        effort_matched_rule: None,
        effort_reasons: None,
        model_override: None,
        driver: None,
        ci_attempt_budget: None,
        ci_attempts_used: 0,
        ci_required_state: None,
        ci_required_detail: None,
        review_required_state: None,
        review_required_detail: None,
        pr_state_polled_at: None,
        merge_queue_state: None,
        merge_queue_detail: None,
        merge_intent: None,
        pr_mergeable_state: None,
        conflict_resolution_deferred: false,
        auto_stop_notice: None,
        reasoning: None,
        external_ref: None,
        parent_task_id: parent.map(str::to_owned),
        revision_seq: None,
        revision_parent_pr_url: None,
        has_in_progress_revision: false,
        merge_revision_work: None,
        in_revision_blocked_only: false,
        in_progress_revision_status: None,
        blocked_status_summary: None,
        blocked_prerequisites: Vec::new(),
        block_state: None,
        revision_block_state: None,
        has_in_progress_ci_fix_revision: false,
        has_attachments: false,
        source_automation_id: None,
        review_cycle: 0,
        last_reviewed_sha: None,
        ai_reviewing: false,
        board_folded_revision: false,
        ai_review_stage: None,
        ai_review_state: None,
        ai_review_badge: None,
        ai_review_findings_revision_id: None,
        ready_for_review: false,
        review_section: None,
        pr_updated_at: None,
        review_blocked_reason: None,
        review_card_summary: None,
        review_blocked_category: None,
        ci_failure_classifications: Vec::new(),
        ci_state: None,
        merge_blocking_state: None,
        merge_popover_status: None,
        file_count_allowance: None,
        navigator: None,
        doc_link_state: None,
        review_guide_lifecycle: None,
        review_guide_readable_version_id: None,
        review_guide_selected_comparison_id: None,
        review_guide_stale_source: None,
        review_guide_error: None,
        review_guide_update_status: None,
        review_guide_eligible: None,
        review_guide_skip_reason: None,
        origin_task_short_id: None,
        origin_pr_number: None,
        completed_at: None,
        dispatch_failed_reason: None,
        dispatch_failed_error: None,
        dispatch_failed_at: None,
        tags: vec![],
        provenance: None,
    }
}

mod cancel_provenance_paths_tests;
mod claimed_dispatch_tests;
mod latest_local_execution_tests;
mod list_runs_filters;
mod metrics_store_tests;
mod predecessor_lease_hold_tests;
mod queued_display_tests;
mod queued_wait_tests;
mod review_head_wait_tests;
mod review_skip_settlement_tests;
mod startup_wait_tests;
mod t01;
mod t02;
mod t03;
mod t04;
mod wait_root_tests;
// t05 was split by functionality into the descriptively-named sibling
// modules below (project design-doc/audit, resolve_repo, effort/model,
// schema migrations, short_id allocator, work-item writes, CI remediation).
mod ai_review_state_tests;
mod answer_continuation;
mod attention_group_closure_reason_tests;
mod blocked_workspace_tests;
mod board_mutation_events;
mod ci_remediation_tests;
mod current_head_review_badge_tests;
mod dead_chain_tail_tests;
mod decision_tests;
mod design_doc_audit_tests;
mod dispatch_focus_tests;
mod effort_model_tests;
mod followup_gating_tests;
mod followup_membership_tests;
mod human_driven_tests;
mod idea_tests;
mod legacy_store_cleanup_tests;
mod preserved_cleanup_tests;
mod progression_candidates_tests;
mod project_membership_move_tests;
mod provider_credit_tests;
mod remediation_state;
mod resolve_repo_tests;
mod review_batch_remint_tests;
mod review_batches_tests;
mod review_dispatch_failure_recovery_tests;
mod review_guide_state_tests;
mod review_verdicts_tests;
mod revision_ai_review_tests;
mod revision_recovery;
mod revision_sequencing;
mod run_context_shape_tests;
mod semantic_progress_tests;
mod short_id_alloc_tests;
mod t06;
mod t07;
mod t08;
mod t09;
mod t10;
mod t11;
mod t12;
mod t13;
mod t14;
mod t15;
mod t16;
mod t17;
mod t18;
mod t19;
mod t20;
mod t21;
mod t22;
mod t23;
mod t24;
mod t25;
mod t26;
mod t27;
mod t28;
mod t29;
mod t30;
mod t31;
mod t32;
mod t33;
mod t34;
mod tmux_pane_observation_tests;
mod unpark_reconcile_tests;
mod updated_reply_projections;
mod work_item_tags_tests;
mod work_item_write_tests;

mod board_review_cache_tests;
mod board_runtime_cache_tests;
mod progression_sweep_transaction_tests;
mod sweep_read_budget_tests;

// Seeded-board scale tests and production-cardinality measurements. They are
// compiled only into `:work_db_scale_test` (`--cfg=boss_scale_tests`), which
// runs every test whose path contains `scale`. A cfg-gated module whose path
// lacks that word is a silent miss; `scale_selection_guard` fails the target
// if that happens. See the target's comment in BUILD.bazel.
#[cfg(boss_scale_tests)]
mod progression_sweep_scale_tests;
mod wait_scale_fixture;
#[cfg(boss_scale_tests)]
mod wait_scale_tests;
#[cfg(boss_scale_tests)]
#[path = "tests/work_tree_read_budget.rs"]
mod work_tree_scale_read_budget;
#[cfg(boss_scale_tests)]
mod work_tree_scale_tests;

mod board_lane_read_tests;
#[cfg(boss_scale_tests)]
mod scale_selection_guard {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// `TESTBRIDGE_TEST_ONLY=scale` must run every cfg-gated test module and
    /// must not also select an ungated test. A new gated module whose path
    /// lacks `scale` compiles here but would never run; an ungated test with
    /// `scale` in its path would run in both targets.
    #[test]
    fn cfg_gated_modules_match_the_name_filter() {
        // Read at run time: a compile-time value would bake the build sandbox
        // path into the test binary.
        let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set when a test runs");
        let gated = cfg_gated_mod_names(&PathBuf::from(manifest_dir).join("src"));
        assert!(
            !gated.is_empty(),
            "expected at least one #[cfg(boss_scale_tests)] module under src/"
        );

        let listed = list_tests();
        const FILTER: &str = "scale";
        for module in &gated {
            let in_mod: Vec<_> = listed.iter().filter(|name| path_has_segment(name, module)).collect();
            // Fixture-only modules (e.g. `wait_scale_fixture`) have no tests.
            if in_mod.is_empty() {
                continue;
            }
            for name in &in_mod {
                assert!(
                    name.contains(FILTER),
                    "{name} is compiled under cfg(boss_scale_tests) in `{module}` \
                     but does not contain {FILTER:?}, so TESTBRIDGE_TEST_ONLY would skip it"
                );
            }
        }
        for name in &listed {
            if !name.contains(FILTER) {
                continue;
            }
            let in_gated = gated.iter().any(|module| path_has_segment(name, module));
            assert!(
                in_gated,
                "{name} matches the scale filter but is not under a cfg(boss_scale_tests) \
                 module, so it would also run in work_db_test"
            );
        }
    }

    fn path_has_segment(test: &str, segment: &str) -> bool {
        test.split("::").any(|part| part == segment)
    }

    fn cfg_gated_mod_names(src: &Path) -> Vec<String> {
        let mut files = Vec::new();
        collect_rs_files(src, &mut files);
        let mut names = Vec::new();
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            let mut pending = false;
            for line in text.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with("#[cfg") && trimmed.contains("boss_scale_tests") {
                    pending = true;
                    continue;
                }
                if !pending {
                    continue;
                }
                if trimmed.starts_with("#[") {
                    continue;
                }
                pending = false;
                let Some(rest) = trimmed.strip_prefix("mod ") else {
                    continue;
                };
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !name.is_empty() {
                    names.push(name);
                }
            }
        }
        names.sort();
        names.dedup();
        names
    }

    fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    fn list_tests() -> Vec<String> {
        let exe = std::env::current_exe().expect("current test binary");
        let output = Command::new(exe)
            .arg("--list")
            .env_remove("TESTBRIDGE_TEST_ONLY")
            .output()
            .expect("list tests in this binary");
        assert!(
            output.status.success(),
            "test binary --list failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.strip_suffix(": test").map(str::trim).map(str::to_owned))
            .collect()
    }
}
mod board_patch_tests;

mod design_doc_contention_tests;

#[cfg(boss_scale_tests)]
mod board_projection_scale;
mod board_projection_tests;
mod navigator_projection_tests;

mod task_status_audit_tests;

mod auto_stop_notice_tests;

mod stuck_report_progress_tests;
mod stuck_report_tests;

mod ci_coordinator_judgement_tests;
mod ci_observed_head_sha_migration_tests;
mod conflict_mismatch_tests;
mod cross_product_dependency_tests;
mod gatekeeper_backlog_pacing_tests;
mod gatekeeper_card_effects_tests;
mod gatekeeper_owner_pending_tests;
mod gatekeeper_routing_tests;
mod operator_disposition_tests;
mod retired_attempt_decision_tests;
mod stuck_snapshot_tests;

mod upkeep_producer_tests;

fn small_followup_shape() -> boss_protocol::FollowupShapeAssessment {
    boss_protocol::FollowupShapeAssessment {
        estimated_pr_count: 1,
        estimated_file_count: 4,
        single_pr_file_target: 25,
        rationale: "One implementation and its tests, within repository sizing guidance".into(),
    }
}

mod followup_shape_tests;

mod attention_report_tests;
mod candidate_tasks_tests;
