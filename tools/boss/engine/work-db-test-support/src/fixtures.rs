//! Common entity and execution fixture builders over production [`WorkDb`].

use anyhow::Context;
use boss_protocol::{
    Automation, AutomationTrigger, BranchNaming, CreateAutomationInput, CreateChoreInput, CreateExecutionInput,
    CreateProductInput, ExecutionKind, ExecutionStatus, FinishExecutionRunInput, Product, RequestExecutionInput, Task,
    WorkExecution, WorkItemPatch,
};
use boss_work_db::WorkDb;
use boss_work_db_fixtures::WorkDbFixtures;

/// Default product repository URL (`git@github.com:spinyfin/mono.git`) used when a helper does not take a URL.
pub const TEST_REPO_REMOTE_URL: &str = "git@github.com:spinyfin/mono.git";

/// Insert or replace a `host_capabilities` row. Product and chore helpers seed `local` / `driver=claude` this way.
pub fn insert_host_capability(db: &WorkDb, host_id: &str, capability: &str, source: &str) {
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO host_capabilities (host_id, capability, source)
         VALUES (?1, ?2, ?3)",
        rusqlite::params![host_id, capability, source],
    )
    .unwrap();
}

/// Create a product, seeding the local `driver=claude` host capability first. `None` leaves `repo_remote_url` unset.
pub fn create_test_product_with_repo(db: &WorkDb, name: &str, repo_remote_url: Option<&str>) -> Product {
    insert_host_capability(db, "local", "driver=claude", "auto");
    db.create_product(
        CreateProductInput::builder()
            .name(name)
            .maybe_repo_remote_url(repo_remote_url.map(str::to_owned))
            .build(),
    )
    .unwrap()
}

/// Create a named product at [`TEST_REPO_REMOTE_URL`], seeding the local `driver=claude` host capability.
pub fn create_test_product_named(db: &WorkDb, name: &str) -> Product {
    create_test_product_with_repo(db, name, Some(TEST_REPO_REMOTE_URL))
}

/// Create a product named `Boss` at [`TEST_REPO_REMOTE_URL`], seeding the local `driver=claude` host capability.
pub fn create_test_product(db: &WorkDb) -> Product {
    create_test_product_named(db, "Boss")
}

/// Create a chore with default autostart, seeding the local `driver=claude` host capability first.
pub fn create_test_chore(db: &WorkDb, product_id: impl Into<String>, name: impl Into<String>) -> Task {
    insert_host_capability(db, "local", "driver=claude", "auto");
    db.fixture_chore(CreateChoreInput::builder().product_id(product_id).name(name).build())
        .unwrap()
}

/// Create a chore with `autostart` false, seeding the local `driver=claude` host capability first.
pub fn create_test_chore_manual(db: &WorkDb, product_id: impl Into<String>, name: impl Into<String>) -> Task {
    insert_host_capability(db, "local", "driver=claude", "auto");
    db.fixture_chore(
        CreateChoreInput::builder()
            .product_id(product_id)
            .name(name)
            .autostart(false)
            .build(),
    )
    .unwrap()
}

/// Enable automatic dispatch for an existing fixture item.
pub fn enable_autostart(db: &WorkDb, work_item_id: &str) {
    db.update_work_item(
        work_item_id,
        WorkItemPatch {
            autostart: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
}

/// Request a human-initiated start, including for items with autostart off.
/// Unlike raw row fixtures, this follows admission and reuses live executions.
pub fn request_manual_execution(db: &WorkDb, work_item_id: impl Into<String>) -> WorkExecution {
    db.request_execution(
        RequestExecutionInput::builder()
            .work_item_id(work_item_id)
            .explicit_start(true)
            .build(),
    )
    .unwrap()
}

/// Insert a raw ready row for automatic dispatch or historical-state fixtures.
pub fn create_ready_chore_execution(db: &WorkDb, work_item_id: impl Into<String>) -> WorkExecution {
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(work_item_id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Ready)
            .build(),
    )
    .unwrap()
}

/// Create a product named `test-product` at `https://github.com/test/repo` and return its id.
///
/// Seeds the local `driver=claude` host capability first, matching
/// [`create_test_product_with_repo`].
pub fn create_product(db: &WorkDb) -> String {
    create_test_product_with_repo(db, "test-product", Some("https://github.com/test/repo")).id
}

/// Create a chore, mark it `active`, and return its id.
///
/// Does not seed host capabilities; pair with [`create_product`] or
/// [`create_test_product`] which do.
pub fn create_active_chore(db: &WorkDb, product_id: &str, name: &str) -> String {
    let chore = db
        .fixture_chore(CreateChoreInput::builder().product_id(product_id).name(name).build())
        .unwrap();
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("active".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    chore.id
}

pub fn create_execution_started_secs_ago(db: &WorkDb, work_item_id: &str, secs_ago: u64) -> String {
    let execution = request_manual_execution(db, work_item_id);
    let started_at = boss_engine_utils::epoch_time::now_epoch_secs()
        .saturating_sub(secs_ago as i64)
        .max(0);
    db.force_started_at_for_test(&execution.id, started_at).unwrap();
    execution.id
}

pub fn create_execution_started_now(db: &WorkDb, work_item_id: &str) -> String {
    create_execution_started_secs_ago(db, work_item_id, 0)
}

pub fn create_old_execution(db: &WorkDb, work_item_id: &str) -> String {
    create_execution_started_secs_ago(db, work_item_id, 300)
}

pub fn finish_run_worker_pane_alive(db: &WorkDb, execution_id: &str, run_id: &str, result_summary: Option<&str>) {
    db.finish_execution_run(
        FinishExecutionRunInput::builder()
            .execution_id(execution_id)
            .run_id(run_id)
            .execution_status(ExecutionStatus::Running)
            .run_status("completed")
            .maybe_result_summary(result_summary)
            .build(),
    )
    .unwrap();
}

pub fn create_spawned_execution(db: &WorkDb, work_item_id: &str, shell_pid: i64) -> String {
    let execution_id = create_old_execution(db, work_item_id);
    let (_exec, run) = db
        .start_execution_run(&execution_id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    assert!(
        db.set_run_shell_pid_for_execution(&execution_id, shell_pid).unwrap(),
        "the run row must exist before a shell pid can be recorded against it",
    );
    finish_run_worker_pane_alive(db, &execution_id, &run.id, Some("Spawned worker pane in slot 1."));
    execution_id
}

pub fn start_tmux_run(db: &WorkDb) -> (String, String) {
    let product = create_test_product(db);
    let chore = create_test_chore(db, product.id.clone(), "Cleanup");
    let execution = create_ready_chore_execution(db, chore.id.clone());
    db.start_execution_run(
        &execution.id,
        "worker-1",
        "mono",
        "lease-1",
        "mono-agent-001",
        "/tmp/mono-agent-001",
    )
    .unwrap();
    assert!(
        db.record_tmux_spawn_intent_for_execution(&execution.id, "boss", "boss-worker-1", "tok-1")
            .unwrap()
    );
    assert!(
        db.record_tmux_session_created_for_execution(&execution.id, "tok-1", 4242)
            .unwrap()
    );
    (execution.id, "tok-1".to_owned())
}

pub fn seed_daily_automation(db: &WorkDb, product_id: &str) -> Automation {
    db.create_automation(
        CreateAutomationInput::builder()
            .product_id(product_id.to_owned())
            .name("daily")
            .trigger(AutomationTrigger::Schedule {
                cron: "0 14 * * *".to_owned(),
                timezone: "UTC".to_owned(),
            })
            .standing_instruction("do the thing")
            .build(),
    )
    .unwrap()
}

/// Overwrite every execution row for `work_item_id` to `status`.
///
/// Fixtures use this to put a sibling execution in a terminal state without
/// running the production finish path.
pub fn force_execution_status_for_test(db: &WorkDb, work_item_id: &str, status: ExecutionStatus) -> anyhow::Result<()> {
    let conn = db.connect()?;
    conn.execute(
        "UPDATE work_executions SET status = ?2 WHERE work_item_id = ?1",
        rusqlite::params![work_item_id, status.as_str()],
    )?;
    Ok(())
}

/// Set a task's `updated_at` to the supplied epoch seconds for deterministic
/// test timing.
pub fn force_updated_at_for_test(db: &WorkDb, work_item_id: &str, epoch_secs: i64) -> anyhow::Result<()> {
    let conn = db.connect()?;
    conn.execute(
        "UPDATE tasks SET updated_at = ?2 WHERE id = ?1",
        rusqlite::params![work_item_id, epoch_secs.to_string()],
    )?;
    Ok(())
}

/// Force `completed_at` to an exact epoch-seconds value on an existing row,
/// bypassing the normal `COALESCE(completed_at, now)` write-once semantics.
pub fn force_completed_at_for_test(db: &WorkDb, work_item_id: &str, epoch_secs: i64) -> anyhow::Result<()> {
    let conn = db.connect()?;
    conn.execute(
        "UPDATE tasks SET completed_at = ?2 WHERE id = ?1",
        rusqlite::params![work_item_id, epoch_secs.to_string()],
    )?;
    Ok(())
}

/// Insert a terminal `work_executions` row with the given `kind` and `status`
/// to build churn-guard fixtures.
pub fn insert_terminal_execution_for_test(
    db: &WorkDb,
    work_item_id: &str,
    kind: &str,
    status: &str,
    created_at_epoch: i64,
) -> anyhow::Result<()> {
    let conn = db.connect()?;
    let id = format!("exec-test-{}-{}-{}", kind, work_item_id, created_at_epoch);
    conn.execute(
        "INSERT INTO work_executions
           (id, work_item_id, kind, status, repo_remote_url,
            priority, created_at)
         VALUES (?1, ?2, ?3, ?4,
                 'https://github.com/test/repo', 0, ?5)",
        rusqlite::params![id, work_item_id, kind, status, created_at_epoch.to_string()],
    )?;
    Ok(())
}

/// Rewrite `created_at` on every terminal execution for a work item to the
/// given epoch to simulate the churn guard's trailing window draining.
pub fn backdate_terminal_executions_for_test(
    db: &WorkDb,
    work_item_id: &str,
    created_at_epoch: i64,
) -> anyhow::Result<()> {
    let conn = db.connect()?;
    conn.execute(
        "UPDATE work_executions
            SET created_at = ?2
          WHERE work_item_id = ?1
            AND status IN ('orphaned', 'abandoned', 'failed')",
        rusqlite::params![work_item_id, created_at_epoch.to_string()],
    )?;
    Ok(())
}

/// Overwrite `branch_naming` for an execution row.
pub fn force_branch_naming_for_test(db: &WorkDb, execution_id: &str, naming: &BranchNaming) -> anyhow::Result<()> {
    let json = serde_json::to_string(naming)
        .with_context(|| format!("failed to serialise BranchNaming for {execution_id}"))?;
    let conn = db.connect()?;
    conn.execute(
        "UPDATE work_executions SET branch_naming = ?2 WHERE id = ?1",
        rusqlite::params![execution_id, json],
    )?;
    Ok(())
}

/// Clear `transcript_path` on a `work_runs` row.
pub fn clear_run_transcript_path_for_test(db: &WorkDb, run_id: &str) -> anyhow::Result<()> {
    let conn = db.connect()?;
    conn.execute(
        "UPDATE work_runs SET transcript_path = NULL WHERE id = ?1",
        rusqlite::params![run_id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::open_db;

    #[test]
    fn builders_seed_product_chore_autostart_and_ready_execution() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        assert_eq!(product.name, "Boss");
        assert_eq!(product.repo_remote_url.as_deref(), Some(TEST_REPO_REMOTE_URL));

        let chore = create_test_chore_manual(&db, &product.id, "Manual");
        assert!(!chore.autostart);

        enable_autostart(&db, &chore.id);
        let boss_protocol::WorkItem::Chore(updated) = db.get_work_item(&chore.id).unwrap() else {
            panic!("expected chore work item");
        };
        assert!(updated.autostart);

        let execution = create_ready_chore_execution(&db, &chore.id);
        assert_eq!(execution.work_item_id, chore.id);
        assert_eq!(execution.kind, ExecutionKind::ChoreImplementation);
        assert_eq!(execution.status, ExecutionStatus::Ready);

        let product_id = create_product(&db);
        let active = create_active_chore(&db, &product_id, "Active");
        let boss_protocol::WorkItem::Chore(active_item) = db.get_work_item(&active).unwrap() else {
            panic!("expected chore work item");
        };
        assert_eq!(active_item.status, boss_protocol::TaskStatus::Active);

        force_execution_status_for_test(&db, &chore.id, ExecutionStatus::Completed).unwrap();
        let executions = db.list_executions(Some(&chore.id)).unwrap();
        assert!(executions.iter().all(|row| row.status == ExecutionStatus::Completed));
    }

    #[test]
    fn create_execution_started_secs_ago_honours_injected_clock() {
        let _guard = boss_engine_utils::epoch_time::NowGuard::set(1_700_000_000);
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "Clock");
        let id = create_execution_started_secs_ago(&db, &chore.id, 300);
        let execution = db.get_execution(&id).unwrap();
        assert_eq!(execution.started_at.as_deref(), Some("1699999700"));
    }
}
