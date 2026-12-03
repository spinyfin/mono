use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use std::path::PathBuf;

use boss_engine_worker_bin::resolve_claude_agent_acp;

use super::{COORDINATOR_ACP_ADAPTER_CMD_ENV, DEFAULT_ADAPTER_PROGRAM, resolve_adapter_command};

fn bundled(engine: &Path, bin_dir: Option<&Path>) -> impl FnOnce() -> Option<PathBuf> {
    let engine = engine.to_path_buf();
    let bin_dir = bin_dir.map(Path::to_path_buf);
    move || resolve_claude_agent_acp(&engine, None, bin_dir.as_deref())
}

fn executable(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn bundle_and_engine_sibling_resolve_without_path_search() {
    let temp = tempfile::tempdir().unwrap();
    let engine = temp.path().join("engine");
    let sibling = temp.path().join(DEFAULT_ADAPTER_PROGRAM);
    executable(&sibling);
    assert_eq!(
        resolve_adapter_command(None, bundled(&engine, None)).unwrap(),
        (sibling, vec![])
    );

    let bundle = temp.path().join("Boss.app/Contents/Resources/bin");
    let adapter = bundle.join(DEFAULT_ADAPTER_PROGRAM);
    executable(&adapter);
    assert_eq!(
        resolve_adapter_command(None, bundled(&engine, Some(&bundle))).unwrap(),
        (adapter, vec![])
    );
}

#[test]
fn configured_command_wins_and_preserves_arguments() {
    let temp = tempfile::tempdir().unwrap();
    let engine = temp.path().join("engine");
    executable(&temp.path().join(DEFAULT_ADAPTER_PROGRAM));
    let custom = temp.path().join("custom adapter");
    executable(&custom);
    let argv = vec![custom.display().to_string(), "argument with spaces".to_owned()];
    assert_eq!(
        resolve_adapter_command(Some(&argv), bundled(&engine, None)).unwrap(),
        (custom, vec!["argument with spaces".to_owned()])
    );
}

#[test]
fn invalid_override_does_not_fall_back_to_bundle() {
    let temp = tempfile::tempdir().unwrap();
    let engine = temp.path().join("engine");
    executable(&temp.path().join(DEFAULT_ADAPTER_PROGRAM));
    let argv = vec![temp.path().join("missing").display().to_string()];
    let error = resolve_adapter_command(Some(&argv), bundled(&engine, None))
        .unwrap_err()
        .to_string();
    assert!(error.contains("configured ACP adapter"), "{error}");
    assert!(error.contains(COORDINATOR_ACP_ADAPTER_CMD_ENV), "{error}");
    assert!(resolve_adapter_command(Some(&[]), bundled(&engine, None)).is_err());
}

#[test]
fn missing_or_nonexecutable_bundle_has_actionable_preflight_error() {
    let temp = tempfile::tempdir().unwrap();
    let engine = temp.path().join("engine");
    let error = resolve_adapter_command(None, bundled(&engine, None))
        .unwrap_err()
        .to_string();
    assert!(error.contains("reinstall Boss"), "{error}");
    assert!(error.contains(COORDINATOR_ACP_ADAPTER_CMD_ENV), "{error}");

    let adapter = temp.path().join(DEFAULT_ADAPTER_PROGRAM);
    fs::write(&adapter, "not executable").unwrap();
    fs::set_permissions(&adapter, fs::Permissions::from_mode(0o644)).unwrap();
    let error = resolve_adapter_command(None, bundled(&engine, None))
        .unwrap_err()
        .to_string();
    assert!(error.contains("bundled ACP adapter"), "{error}");
    assert!(error.contains("not executable"), "{error}");
}
