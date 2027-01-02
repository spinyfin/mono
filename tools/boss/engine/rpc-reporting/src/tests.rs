use super::*;
use async_trait::async_trait;

pub(crate) use boss_rpc_handler_context::test_support::make_session_sink;

pub(crate) struct TestServices {
    pub work_db: Arc<WorkDb>,
    pub feature_flags: boss_feature_flags::FeatureFlagsStore,
    usage_page_cache: boss_usage_report::UsagePageCache,
}

pub(crate) fn test_services() -> (Arc<TestServices>, tempfile::TempDir) {
    let mut flags = boss_feature_flags::REGISTRY.clone();
    flags.extend(crate::flags::FLAGS.iter().map(|entry| entry.spec.clone()));
    test_services_with_flag_registries(flags, boss_feature_flags::EXPERIMENT_REGISTRY.clone())
}

pub(crate) fn test_services_with_flag_registries(
    flags: Vec<boss_feature_flags::FeatureFlagSpec>,
    experiments: Vec<boss_feature_flags::ExperimentSpec>,
) -> (Arc<TestServices>, tempfile::TempDir) {
    let (dir, db) = boss_work_db_test_support::open_db();
    let state = Arc::new(TestServices {
        work_db: Arc::new(db),
        feature_flags: boss_feature_flags::FeatureFlagsStore::with_registries(
            dir.path().join("flags.json"),
            flags,
            experiments,
        ),
        usage_page_cache: boss_usage_report::UsagePageCache::default(),
    });
    (state, dir)
}

#[async_trait]
impl WorkItemResolver for TestServices {
    async fn resolve_work_item_id(&self, id: &str) -> anyhow::Result<String> {
        self.work_db.resolve_work_item_ref(id)
    }
    async fn resolve_work_item_id_including_deleted(&self, id: &str) -> anyhow::Result<String> {
        self.work_db.resolve_work_item_ref_including_deleted(id)
    }
}

impl ReportingServices for TestServices {
    fn feature_flags(&self) -> &boss_feature_flags::FeatureFlagsStore {
        &self.feature_flags
    }
    fn usage_page_cache(&self) -> &boss_usage_report::UsagePageCache {
        &self.usage_page_cache
    }
    fn spawn_coordinator_usage_refresh(self: Arc<Self>) {}
    fn probe_recorded_pid(&self, _: Option<i64>) -> bool {
        false
    }
    fn quota_calibration(&self) -> Option<boss_protocol::QuotaCalibrationReport> {
        None
    }
    fn kiro_allowance(&self) -> boss_protocol::KiroAllowance {
        boss_protocol::KiroAllowance {
            allowance_credits: None,
            allowance_source: None,
        }
    }
}
