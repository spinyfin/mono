//! Compatibility modules over production objects and shared neutral recipes.

pub mod test_support {
    pub use boss_work_db_test_support::test_support::*;
    // These helpers exchange only the single WorkDb identity, protocol values,
    // paths or process handles. Do not re-export legacy service traits here.
    pub use crate::{AlwaysSucceedsCube, AlwaysSucceedsRunner};
    pub use boss_completion_service_fixtures::counting_source_collector;
    pub use boss_engine_test_support::{
        ProcessGroupChild, confirm_remote_test_recovery, declare_no_changes_needed, preserve_test_workspace,
        record_remote_test_recovery, release_finished_execution_lease, seed_empty_execution_bookmark,
        seed_published_guide_comment, source_capture_packet, spawn_group_leader_sleeper, spawn_setsid_sleeper,
        unstamped_codex_guide, wait_for_source_capture,
    };
}

pub mod audit {
    pub use boss_engine_runtime::audit::*;
    pub fn lock_audit_globals_for_tests() -> std::sync::MutexGuard<'static, ()> {
        boss_engine_runtime::audit::__fixture_lock_audit_globals_for_tests()
    }
}

pub mod build_info {
    pub use crate::{eager_init_called as eager_init_called_for_test, reset_eager_init as reset_eager_init_for_test};
    pub use boss_engine_runtime::build_info::*;
}

pub mod board_invalidation_metrics {
    pub use boss_engine_runtime::board_invalidation_metrics::*;
    use boss_metrics::Registry;
    use boss_protocol::InvalidationClass;
    pub fn pushes(registry: &Registry, source: &str, class: InvalidationClass) -> u64 {
        boss_engine_runtime::board_invalidation_metrics::__fixture_pushes(registry, source, class)
    }
    pub fn full_assemblies(registry: &Registry) -> u64 {
        boss_engine_runtime::board_invalidation_metrics::__fixture_full_assemblies(registry)
    }
    pub fn runtime_patches(registry: &Registry) -> u64 {
        boss_engine_runtime::board_invalidation_metrics::__fixture_runtime_patches(registry)
    }
}

pub mod frontend_metrics {
    pub use boss_rpc_session_queue::frontend_metrics::*;
    pub fn test_registry() -> std::sync::Arc<boss_metrics::Registry> {
        boss_rpc_session_queue::frontend_metrics::__fixture_test_registry()
    }
}
