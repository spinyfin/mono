//! Exercise workspace ownership through real provisioning, both integrity
//! implementations, and teardown; no Kiro login or model call is required.

use std::fs;

use super::home::{KiroRuntimeState, reclaim_kiro_run};
use super::integrity::{INTEGRITY_MANIFEST_FILENAME, read_manifest, verify_workspace_scopes, workspace_root_key};
use super::tests::{KiroTestFixture, assert_python_gate_rejects, python_gate_output};
use super::{KIRO_SONNET_MODEL, KiroDriver};
use crate::{AgentDriver, SpawnRequest};

async fn provision(fx: &KiroTestFixture, run: &str) -> KiroRuntimeState {
    let state = KiroDriver::default()
        .provision_workspace(&fx.workspace, "brief", run)
        .await
        .unwrap()
        .unwrap();
    KiroRuntimeState::from_driver_runtime_state(&state).unwrap()
}

#[tokio::test]
async fn run_teardown_removes_every_owned_workspace_entry() {
    let fx = KiroTestFixture::new(None, true);
    let runtime = provision(&fx, "workspace-clean").await;
    assert!(fx.workspace.join(".kiro/agents").is_dir());
    verify_workspace_scopes(&fx.workspace).unwrap();
    let manifest = read_manifest(&runtime.control_dir.join(INTEGRITY_MANIFEST_FILENAME)).unwrap();
    let output = python_gate_output(&runtime.control_dir, &manifest);
    // A fresh run is waiting for the native handshake, not refusing its workspace.
    assert_eq!(
        output.status.code(),
        Some(75),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    reclaim_kiro_run(&runtime).unwrap();
    assert!(!fx.workspace.join(".kiro").exists());
    assert!(fx.workspace.join("AGENTS.md").is_file());
    reclaim_kiro_run(&runtime).unwrap();
}

#[tokio::test]
async fn crashed_run_empty_directories_are_reclaimed_by_the_next_run() {
    let fx = KiroTestFixture::new(None, true);
    let crashed = provision(&fx, "workspace-crashed").await;
    // Leave the old run on disk, as after engine/process death.
    let next = provision(&fx, "workspace-next").await;
    verify_workspace_scopes(&fx.workspace).unwrap();
    // Late teardown of the prior execution must not remove the next run's scope.
    reclaim_kiro_run(&crashed).unwrap();
    assert!(fx.workspace.join(".kiro/agents").is_dir());
    reclaim_kiro_run(&next).unwrap();
    assert!(!fx.workspace.join(".kiro").exists());
}

#[tokio::test]
async fn ownership_survives_removal_of_all_temporary_kiro_homes() {
    let fx = KiroTestFixture::new(None, true);
    let crashed = provision(&fx, "workspace-before-reboot").await;
    fs::remove_dir_all(super::home::kiro_homes_root()).unwrap();
    assert!(!crashed.container_dir.exists());
    assert!(fx.workspace.join(".kiro/agents").is_dir());
    let next = provision(&fx, "workspace-after-reboot").await;
    verify_workspace_scopes(&fx.workspace).unwrap();
    reclaim_kiro_run(&next).unwrap();
    assert!(!fx.workspace.join(".kiro").exists());
}

#[tokio::test]
async fn foreign_agent_in_owned_directory_refuses_spawn_and_reclamation() {
    let fx = KiroTestFixture::new(None, true);
    let runtime = provision(&fx, "workspace-foreign").await;
    let foreign = fx.workspace.join(".kiro/agents/foreign.json");
    fs::write(&foreign, b"{}\n").unwrap();
    let error = verify_workspace_scopes(&fx.workspace).unwrap_err().to_string();
    assert!(error.contains("foreign.json"), "{error}");
    let manifest = read_manifest(&runtime.control_dir.join(INTEGRITY_MANIFEST_FILENAME)).unwrap();
    assert_python_gate_rejects(&runtime.control_dir, &manifest, "scope=workspace");
    let driver = KiroDriver::default();
    let plan = driver.spawn_invocation(
        SpawnRequest::builder()
            .model(KIRO_SONNET_MODEL)
            .effort("low")
            .non_opus_auto_mode(false)
            .run_id(&runtime.run_id)
            .build(),
    );
    assert!(plan.command.contains("foreign.json"), "{}", plan.command);
    assert!(reclaim_kiro_run(&runtime).is_err());
    assert!(
        driver
            .provision_workspace(&fx.workspace, "brief", "workspace-refused")
            .await
            .is_err()
    );
    assert_eq!(fs::read(foreign).unwrap(), b"{}\n");
}

#[tokio::test]
async fn unowned_empty_directory_is_not_adopted_even_with_a_matching_gitignore() {
    let fx = KiroTestFixture::new(None, true);
    fs::create_dir_all(fx.workspace.join(".kiro/agents")).unwrap();
    fs::write(fx.workspace.join(".kiro/.gitignore"), b"*\n").unwrap();
    let error = KiroDriver::default()
        .provision_workspace(&fx.workspace, "brief", "workspace-unowned")
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("foreign workspace Kiro directory"));
    assert!(fx.workspace.join(".kiro/agents").is_dir());
}

#[tokio::test]
async fn replaced_directory_and_symlink_are_never_reclaimed() {
    let fx = KiroTestFixture::new(None, true);
    let runtime = provision(&fx, "workspace-replaced").await;
    let agents = fx.workspace.join(".kiro/agents");
    let original = fx._temp.path().join("original-agents");
    fs::rename(&agents, &original).unwrap();
    fs::create_dir(&agents).unwrap();
    assert!(verify_workspace_scopes(&fx.workspace).is_err());
    assert!(reclaim_kiro_run(&runtime).is_err());
    let manifest = read_manifest(&runtime.control_dir.join(INTEGRITY_MANIFEST_FILENAME)).unwrap();
    assert_python_gate_rejects(&runtime.control_dir, &manifest, "scope=workspace");
    fs::remove_dir(&agents).unwrap();
    std::os::unix::fs::symlink(&original, &agents).unwrap();
    assert!(verify_workspace_scopes(&fx.workspace).is_err());
    assert!(reclaim_kiro_run(&runtime).is_err());
    assert_python_gate_rejects(&runtime.control_dir, &manifest, "scope=workspace");
    assert!(original.is_dir());
}

#[tokio::test]
async fn preexisting_root_and_gitignore_survive_teardown() {
    let fx = KiroTestFixture::new(None, true);
    fs::create_dir(fx.workspace.join(".kiro")).unwrap();
    let ignore = fx.workspace.join(".kiro/.gitignore");
    fs::write(&ignore, b"*\n").unwrap();
    let runtime = provision(&fx, "workspace-existing-root").await;
    reclaim_kiro_run(&runtime).unwrap();
    assert_eq!(fs::read(ignore).unwrap(), b"*\n");
    assert!(!fx.workspace.join(".kiro/agents").exists());
}

#[tokio::test]
async fn disabled_reclamation_leaves_workspace_untouched() {
    let fx = KiroTestFixture::new(None, true);
    let driver = KiroDriver::with_workspace_reclamation(false);
    driver
        .provision_workspace(&fx.workspace, "brief", "workspace-disabled")
        .await
        .unwrap();
    assert!(!fx.workspace.join(".kiro").exists());
    let runtime = provision(&fx, "workspace-enabled").await;
    let error = driver
        .provision_workspace(&fx.workspace, "brief", "workspace-disabled-retry")
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("foreign workspace Kiro directory"));
    driver
        .teardown_workspace(
            Some(&fx.workspace),
            &runtime.run_id,
            Some(&runtime.to_driver_runtime_state()),
        )
        .await
        .unwrap();
    assert!(fx.workspace.join(".kiro/agents").is_dir());
    let next = provision(&fx, "workspace-reenabled").await;
    reclaim_kiro_run(&next).unwrap();
    assert!(!fx.workspace.join(".kiro").exists());
}

#[tokio::test]
async fn stale_receipt_against_gitignore_only_workspace_is_dropped() {
    let fx = KiroTestFixture::new(None, true);
    let crashed = provision(&fx, "workspace-stale-receipt").await;
    fs::remove_dir_all(fx.workspace.join(".kiro")).unwrap();
    fs::create_dir(fx.workspace.join(".kiro")).unwrap();
    fs::write(fx.workspace.join(".kiro/.gitignore"), b"*\n").unwrap();
    assert!(crashed.workspace_ownership_root.is_some());
    let next = provision(&fx, "workspace-after-stale").await;
    verify_workspace_scopes(&fx.workspace).unwrap();
    reclaim_kiro_run(&next).unwrap();
    assert!(!fx.workspace.join(".kiro/agents").exists());
    assert_eq!(fs::read(fx.workspace.join(".kiro/.gitignore")).unwrap(), b"*\n");
}

#[tokio::test]
async fn replaced_gitignore_without_agents_drops_the_stale_receipt() {
    let fx = KiroTestFixture::new(None, true);
    let crashed = provision(&fx, "workspace-replaced-ignore").await;
    fs::remove_dir(fx.workspace.join(".kiro/agents")).unwrap();
    let ignore = fx.workspace.join(".kiro/.gitignore");
    fs::remove_file(&ignore).unwrap();
    fs::write(&ignore, b"*\n").unwrap();
    assert!(crashed.workspace_ownership_root.is_some());
    let next = provision(&fx, "workspace-replaced-ignore-next").await;
    verify_workspace_scopes(&fx.workspace).unwrap();
    reclaim_kiro_run(&next).unwrap();
    assert!(!fx.workspace.join(".kiro/agents").exists());
    assert_eq!(fs::read(ignore).unwrap(), b"*\n");
}

#[tokio::test]
async fn reclaim_removes_receipt_when_workspace_is_gone() {
    let fx = KiroTestFixture::new(None, true);
    let runtime = provision(&fx, "workspace-deleted").await;
    let ownership_root = runtime.workspace_ownership_root.clone().unwrap();
    let receipt = super::workspace::receipt_path(&fx.workspace, &ownership_root);
    assert!(receipt.is_file());
    fs::remove_dir_all(&fx.workspace).unwrap();
    reclaim_kiro_run(&runtime).unwrap();
    assert!(!receipt.exists());
}

#[tokio::test]
async fn injected_cross_device_publish_does_not_leave_a_stale_receipt() {
    let fx = KiroTestFixture::new(None, true);
    super::workspace::test_hooks::fail_next_publish_exdev(&fx.workspace);
    let error = KiroDriver::default()
        .provision_workspace(&fx.workspace, "brief", "workspace-exdev")
        .await
        .unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("cross-device") || message.contains("publishing Kiro workspace directories"),
        "{message}"
    );
    let ownership_root = super::workspace::ownership_root().unwrap();
    let receipt = super::workspace::receipt_path(&fx.workspace, &ownership_root);
    assert!(!receipt.exists(), "{}", receipt.display());
    assert!(!fx.workspace.join(".kiro").exists());
    let runtime = provision(&fx, "workspace-after-exdev").await;
    verify_workspace_scopes(&fx.workspace).unwrap();
    reclaim_kiro_run(&runtime).unwrap();
    assert!(!fx.workspace.join(".kiro").exists());
}

#[tokio::test]
async fn disabled_reclamation_ignores_ownership_receipts() {
    let fx = KiroTestFixture::new(None, true);
    let ownership_root = super::workspace::ownership_root().unwrap();
    fs::create_dir_all(&ownership_root).unwrap();
    let key = workspace_root_key(std::slice::from_ref(&fx.workspace));
    fs::write(ownership_root.join(format!("{key}.json")), b"{not-json").unwrap();
    let driver = KiroDriver::with_workspace_reclamation(false);
    let state = driver
        .provision_workspace(&fx.workspace, "brief", "workspace-corrupt-receipt")
        .await
        .unwrap()
        .unwrap();
    let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();
    let manifest = read_manifest(&runtime.control_dir.join(INTEGRITY_MANIFEST_FILENAME)).unwrap();
    assert!(manifest.workspace_agents_identity.is_none());
    assert!(!fx.workspace.join(".kiro").exists());
}
