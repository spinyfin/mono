//! Fixture behavior compiled against production service identities.
use boss_engine_runtime::merge_poller::{MergeProbe, PrLifecycleState};
use boss_execution_contracts::HostAdapter;
use boss_service_fixture_adapters::merge_poller::{StubProbe, sweep_deferred_review_admission};
use boss_service_fixture_adapters::{handoff_config, has_live_status_slot};
use boss_work_db::{ReviewBatchDispatch, WorkDb};
use std::sync::{Arc, Mutex};

#[tokio::test]
async fn probe_scripts_can_change_between_calls_and_record_failures() {
    let probe = StubProbe::new();
    let url = "https://github.com/example/repo/pull/42";
    assert!(matches!(
        probe.probe(url).await.unwrap().state,
        PrLifecycleState::Open(_)
    ));
    probe.set_with_base_head(url, PrLifecycleState::Merged, "base", "head");
    let merged = probe.probe(url).await.unwrap();
    assert!(matches!(merged.state, PrLifecycleState::Merged));
    assert_eq!(merged.base_ref_oid.as_deref(), Some("base"));
    assert_eq!(merged.head_ref_oid.as_deref(), Some("head"));
    probe.set_err(url, "scripted outage");
    assert_eq!(probe.probe(url).await.unwrap_err().to_string(), "scripted outage");
    probe.set_with_labels(url, PrLifecycleState::ClosedUnmerged, &["ready"]);
    assert_eq!(probe.probe(url).await.unwrap().labels, vec!["ready"]);
    probe.states.lock().unwrap().clear();
    assert!(matches!(
        probe.probe(url).await.unwrap().state,
        PrLifecycleState::Open(_)
    ));
    assert_eq!(probe.call_count(url), 5);
    assert_eq!(*probe.calls.lock().unwrap(), vec![url; 5]);
}

struct CustomHost;
boss_execution_fixture_recipes::stub_host_adapter!([boss_execution_contracts] CustomHost {
    fn host_id(&self) -> &str { "fixture-host" }
    async fn force_release_lease(&self, lease: &str, _: Option<&str>) -> anyhow::Result<()> {
        anyhow::ensure!(lease == "expected", "custom rejection");
        Ok(())
    }
    async fn probe_remote_worker_alive(&self, pid: i64) -> anyhow::Result<Option<bool>> {
        Ok(Some(pid == 42))
    }
});

#[tokio::test]
async fn host_recipe_preserves_custom_overrides_and_defaults() {
    let host = CustomHost;
    assert_eq!(host.host_id(), "fixture-host");
    host.force_release_lease("expected", None).await.unwrap();
    assert!(host.force_release_lease("other", None).await.is_err());
    assert_eq!(host.probe_remote_worker_alive(42).await.unwrap(), Some(true));
    assert_eq!(host.probe_remote_worker_alive(9).await.unwrap(), Some(false));
    assert_eq!(host.command_repr(&["unused"]), None);
    assert!(
        tokio::spawn(async { CustomHost.ensure_repo("unused").await })
            .await
            .unwrap_err()
            .is_panic()
    );
}

#[test]
fn handoff_configuration_uses_its_owned_directory_with_production_runtime() {
    let (config, dir) = handoff_config();
    let _: &boss_engine_runtime::config::RuntimeConfig = &config;
    let path = dir.path().to_path_buf();
    assert_eq!(config.work.cwd, path);
    assert_eq!(config.work.db_path, path.join("state.db"));
    std::fs::write(&config.work.db_path, b"fixture").unwrap();
    drop(config);
    assert!(path.join("state.db").exists());
    drop(dir);
    assert!(!path.exists());
}

struct QuietStatus;
#[async_trait::async_trait]
impl boss_engine_runtime::live_status_loop::LiveStatusBroadcaster for QuietStatus {
    async fn broadcast_live_worker_states(&self) {}
}
#[async_trait::async_trait]
impl boss_engine_runtime::live_status_loop::TranscriptPathResolver for QuietStatus {
    async fn transcript_path(&self, _: &str) -> Option<std::path::PathBuf> {
        None
    }
}

#[tokio::test]
async fn production_slot_observation_tracks_start_replace_and_stop() {
    use boss_engine_runtime::live_status_loop::{LiveStatusManager, LiveStatusRun};
    let manager = LiveStatusManager::new();
    let registry = Arc::new(boss_engine_live_worker_state::LiveWorkerStateRegistry::new());
    let utility = Arc::new(boss_engine_runtime::utility_model::AnthropicUtilityModel::from_lookup(
        None,
        |_| None,
    ));
    assert!(!has_live_status_slot(&manager, 3));
    for run in ["first", "replacement"] {
        manager.start_slot(
            3,
            LiveStatusRun::new(run, Arc::new(boss_engine_runtime::driver::ClaudeDriver)),
            utility.clone(),
            registry.clone(),
            Arc::new(QuietStatus),
            Arc::new(QuietStatus),
        );
        assert!(has_live_status_slot(&manager, 3));
        assert!(!has_live_status_slot(&manager, 4));
    }
    manager.stop_slot(3);
    assert!(!has_live_status_slot(&manager, 3));
}

#[derive(Default)]
struct Admission {
    calls: Mutex<Vec<(String, usize)>>,
}
#[async_trait::async_trait]
impl boss_observation_contracts::ReviewBatchEnqueuer for Admission {
    async fn enqueue(
        &self,
        db: &WorkDb,
        task: &str,
        repo: &str,
        pr: &str,
        pool: usize,
    ) -> anyhow::Result<ReviewBatchDispatch> {
        self.calls.lock().unwrap().push((task.to_owned(), pool));
        db.create_pre_merge_review_batch_for_pool(
            boss_work_db::ReviewBatchCreateInput::builder()
                .cycle_root_id(task)
                .base_sha("base")
                .target_sha("head")
                .phase(boss_protocol::ReviewBatchPhase::PreMerge)
                .pr_number(42)
                .pr_url(pr)
                .classification(
                    boss_protocol::ReviewClassification::builder()
                        .changed_files(vec!["src/lib.rs".to_owned()])
                        .complexity_flags(vec![])
                        .has_production_code(true)
                        .metadata_missing(vec![])
                        .production_languages(vec![boss_protocol::ReviewLanguageBucket::Rust])
                        .profile(boss_protocol::ReviewProfile::Light)
                        .subsystem_buckets(vec!["src".to_owned()])
                        .build(),
                )
                .build(),
            repo,
            pool,
        )
    }
}

#[tokio::test]
async fn production_deferred_admission_preserves_pool_and_default_routing() {
    let (_dir, db) = boss_work_db_test_support::open_db();
    let product = boss_work_db_test_support::create_test_product_with_repo(
        &db,
        "fixture",
        Some("https://github.com/example/repo"),
    );
    let task = boss_work_db_test_support::create_test_chore(&db, &product.id, "deferred admission");
    db.connect().unwrap().execute(
        "UPDATE tasks SET status = 'active', updated_at = '1', pr_url = 'https://github.com/example/repo/pull/42' WHERE id = ?1",
        [&task.id],
    ).unwrap();
    let enqueuer = Admission::default();
    let outcome = sweep_deferred_review_admission(&db, &enqueuer).await;
    assert_eq!(outcome.review_admission_recovered, 1);
    assert_eq!(outcome.review_admission_still_deferred, 0);
    assert_eq!(*enqueuer.calls.lock().unwrap(), vec![(task.id.clone(), 16)]);
    let batches = db.review_batches_for_cycle_root(&task.id).unwrap();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].target_sha, "head");
}
