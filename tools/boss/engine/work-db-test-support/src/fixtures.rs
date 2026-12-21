//! Common entity and execution fixture builders over production [`WorkDb`].

use boss_protocol::{
    CreateChoreInput, CreateExecutionInput, CreateProductInput, ExecutionKind, ExecutionStatus, Product, Task,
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
}
