//! Resolve the pinned ACP runtime without exposing it to worker tool PATHs.

use std::path::PathBuf;

use crate::{BOSS_BIN_DIR_ENV, BUILD_WORKSPACE_DIRECTORY_ENV, ResolvePaths, resolve_engine_binary};

pub const BOSS_OPENCODE_BIN_ENV: &str = "BOSS_OPENCODE_BIN";

/// Resolve only the explicitly selected or engine-owned runtime. Missing
/// installations return `None`; callers must never install or search PATH.
pub fn resolve_opencode(paths: ResolvePaths<'_>) -> Option<PathBuf> {
    resolve_engine_binary("opencode", "tools/boss/opencode-acp/signed/opencode", paths, true)
}

/// Resolve the runtime from the current engine's bundle or Bazel runfiles.
pub fn resolve_opencode_from_process() -> Option<PathBuf> {
    let engine = std::env::current_exe().unwrap_or_default();
    let workspace = std::env::var_os(BUILD_WORKSPACE_DIRECTORY_ENV).map(PathBuf::from);
    let override_path = std::env::var_os(BOSS_OPENCODE_BIN_ENV).map(PathBuf::from);
    let bundle = std::env::var_os(BOSS_BIN_DIR_ENV).map(PathBuf::from);
    resolve_opencode(ResolvePaths {
        engine_path: &engine,
        workspace_dir: workspace.as_deref(),
        env_override: override_path.as_deref(),
        boss_bin_dir: bundle.as_deref(),
        stable_bin_dir: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn resolution_prefers_override_then_bundle_then_runfiles_without_path_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = tmp.path().join("engine");
        let bundle = tmp.path().join("bundle");
        let runfile = tmp
            .path()
            .join("engine.runfiles/_main/tools/boss/opencode-acp/signed/opencode");
        let mut paths = ResolvePaths {
            engine_path: &engine,
            workspace_dir: None,
            env_override: None,
            boss_bin_dir: Some(&bundle),
            stable_bin_dir: None,
        };
        assert_eq!(resolve_opencode(paths), None);
        std::fs::create_dir_all(runfile.parent().unwrap()).unwrap();
        std::fs::write(&runfile, "runtime").unwrap();
        assert_eq!(resolve_opencode(paths), Some(runfile));
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::write(bundle.join("opencode"), "runtime").unwrap();
        assert_eq!(resolve_opencode(paths), Some(bundle.join("opencode")));
        paths.env_override = Some(Path::new("/explicit/opencode"));
        assert_eq!(resolve_opencode(paths), Some(PathBuf::from("/explicit/opencode")));
        assert!(!crate::launcher_names().contains(&"opencode"));
    }
}
