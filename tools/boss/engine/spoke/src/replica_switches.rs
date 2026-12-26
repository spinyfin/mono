//! Apply replicated feature flags before workers start and on pushed updates.
use boss_protocol_spoke::v1::{CommandResult, ResultCode};
use std::path::Path;

pub(crate) fn apply_startup_replica(state_dir: &Path) {
    boss_engine_driver::codex::apply_batched_command_results_flag(
        &boss_engine_driver::github_repo_admin_guard::replica_path(&state_dir.join("events.sock")),
    );
}

pub(crate) fn apply_feature_flags(
    state_dir: &Path,
    command_id: &str,
    flags: &boss_protocol_spoke::v1::FeatureFlags,
    last_generation: &std::sync::atomic::AtomicU64,
) -> CommandResult {
    let path = boss_engine_driver::github_repo_admin_guard::replica_path(&state_dir.join("events.sock"));
    match boss_engine_driver::github_repo_admin_guard::apply_replica_if_fresh(
        &path,
        &flags.toml,
        flags.generation,
        Some(last_generation),
    ) {
        Ok(_) => {
            boss_engine_driver::codex::apply_batched_command_results_flag(&path);
            CommandResult {
                command_id: command_id.into(),
                code: ResultCode::Ok.into(),
                reason: String::new(),
                value: None,
            }
        }
        Err(error) => CommandResult {
            command_id: command_id.into(),
            code: ResultCode::Rejected.into(),
            reason: format!("cannot write feature-flags replica: {error}"),
            value: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    static SWITCH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            boss_engine_driver::codex::set_batched_command_results_enabled(self.0);
        }
    }

    #[test]
    fn pushed_flags_update_the_process_switch() {
        let _lock = SWITCH_LOCK.lock().unwrap();
        let _restore = Restore(boss_engine_driver::codex::batched_command_results_switch_enabled());
        let root = tempfile::tempdir().unwrap();
        let generation = AtomicU64::new(0);
        for (generation_value, enabled) in [(1, false), (2, true)] {
            let flags = boss_protocol_spoke::v1::FeatureFlags {
                toml: format!("codex_batched_command_results = {enabled}\n").into_bytes(),
                generation: generation_value,
            };
            let result = apply_feature_flags(root.path(), "flags", &flags, &generation);
            assert_eq!(result.code, i32::from(ResultCode::Ok));
            assert_eq!(
                boss_engine_driver::codex::batched_command_results_switch_enabled(),
                enabled
            );
        }
    }

    #[test]
    fn startup_loads_the_persisted_replica() {
        let _lock = SWITCH_LOCK.lock().unwrap();
        let _restore = Restore(boss_engine_driver::codex::batched_command_results_switch_enabled());
        let root = tempfile::tempdir().unwrap();
        let path = boss_engine_driver::github_repo_admin_guard::replica_path(&root.path().join("events.sock"));
        for enabled in [false, true] {
            std::fs::write(&path, format!("codex_batched_command_results = {enabled}\n")).unwrap();
            boss_engine_driver::codex::set_batched_command_results_enabled(!enabled);
            apply_startup_replica(root.path());
            assert_eq!(
                boss_engine_driver::codex::batched_command_results_switch_enabled(),
                enabled
            );
        }
    }
}
