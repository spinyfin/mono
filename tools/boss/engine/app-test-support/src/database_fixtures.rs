//! Execution seeding and proposal payload fixtures.
pub struct EmptyProposalWorkspace;

#[async_trait::async_trait]
impl boss_engine_completion::WorkspaceDiffVerifier for EmptyProposalWorkspace {
    async fn is_workspace_contribution_empty(&self, _path: &std::path::Path) -> anyhow::Result<bool> {
        Ok(true)
    }
}

pub fn new_execution_state(
    server_state: &dyn crate::worker_fixture::WorkerFixture,
    chore_name: &str,
) -> (String, String) {
    new_execution_with_repo_state(
        server_state,
        chore_name,
        boss_engine_runtime::test_support::TEST_REPO_REMOTE_URL,
    )
}

pub fn new_execution_with_repo_state(
    server_state: &dyn crate::worker_fixture::WorkerFixture,
    chore_name: &str,
    repo: &str,
) -> (String, String) {
    new_execution_with_repo(server_state.work_db(), chore_name, repo)
}

pub fn task_status_state(
    server_state: &dyn crate::worker_fixture::WorkerFixture,
    work_item_id: &str,
) -> boss_protocol::TaskStatus {
    task_status(server_state.work_db(), work_item_id)
}

pub fn review_classification() -> boss_protocol::ReviewClassification {
    boss_protocol::ReviewClassification::builder()
        .changed_files(vec!["src/lib.rs".to_owned()])
        .complexity_flags(vec![])
        .has_production_code(true)
        .metadata_missing(vec![])
        .production_languages(vec![boss_protocol::ReviewLanguageBucket::Rust])
        .profile(boss_protocol::ReviewProfile::Light)
        .subsystem_buckets(vec!["src".to_owned()])
        .build()
}

pub fn review_report_payload(batch_id: &str, target_sha: &str) -> serde_json::Value {
    serde_json::json!({
        "batch_id": batch_id,
        "target_sha": target_sha,
        "report": {
            "batch_id": batch_id,
            "pr_url": "https://github.com/example/repo/pull/42",
            "target_sha": target_sha,
            "phase": "pre_merge",
            "summary": "Clean.",
            "coverage": {"files_inspected": [], "files_omitted": [], "limitations": []},
            "findings": []
        }
    })
}

pub fn new_execution_with_repo(db: &boss_work_db::WorkDb, chore_name: &str, repo: &str) -> (String, String) {
    let product = boss_engine_runtime::test_support::create_test_product_with_repo(db, "Boss", Some(repo));
    let chore = boss_engine_runtime::test_support::create_test_chore(db, product.id, chore_name);
    let execution = boss_engine_runtime::test_support::create_ready_chore_execution(db, chore.id.clone());
    (execution.id, chore.id)
}

pub fn task_status(db: &boss_work_db::WorkDb, work_item_id: &str) -> boss_protocol::TaskStatus {
    match db.get_work_item(work_item_id).unwrap() {
        boss_work_db::WorkItem::Task(task) | boss_work_db::WorkItem::Chore(task) => task.status,
        other => panic!("expected a task/chore, got {other:?}"),
    }
}
