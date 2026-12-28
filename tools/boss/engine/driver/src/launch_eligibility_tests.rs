//! Eligibility and launch configuration must agree: a driver reported
//! eligible for an execution kind has to accept that run's permission
//! configuration. Every registered driver is walked against every execution
//! kind through its real `write_permission_config`.

use std::fs;
use std::path::Path;

use boss_protocol::{ExecutionKind, TaskKind};
use tempfile::TempDir;

use crate::{DriverRegistry, ExecutionWorkspaceKind, PermissionInput, WorkerKind, worker_kind_for_execution};

const STANDIN_EVENT_FORWARDER: &str = "#!/bin/sh\ncat >/dev/null\n";
/// Guards are Python scripts; some launchers run them as a liveness probe.
const STANDIN_GUARD: &str = "#!/usr/bin/env python3\nimport json\nprint(json.dumps({'decision': 'approve'}))\n";

fn is_eligible(registry: &DriverRegistry, slug: &'static str, kind: &ExecutionKind) -> bool {
    !registry
        .eligible_drivers_for_kind(&TaskKind::Chore, Some(kind), &[slug])
        .is_empty()
}

/// Provision a run of `kind` on `slug` the way dispatch does, then ask the
/// driver to write its permission configuration.
async fn launch(registry: &DriverRegistry, slug: &'static str, kind: &ExecutionKind) -> anyhow::Result<()> {
    let tmp = TempDir::new()?;
    let run_id = format!("launch-{slug}-{}", kind.as_str());
    let workspace = tmp.path().join("workspace");
    fs::create_dir_all(&workspace)?;
    let workspace_kind = if kind.holds_cube_lease() {
        ExecutionWorkspaceKind::Cube
    } else {
        ExecutionWorkspaceKind::Scratch
    };
    let script = |name: &str, body: &str| -> anyhow::Result<std::path::PathBuf> {
        let path = tmp.path().join(name);
        crate::hook_guards::write_executable(&path, body)?;
        Ok(path)
    };
    let mut input = PermissionInput::builder()
        .worker_kind(worker_kind_for_execution(kind))
        .workspace_path(workspace.clone())
        .events_socket_path(tmp.path().join("boss-data/events.sock"))
        .frontend_socket_path(tmp.path().join("frontend.sock"))
        .boss_event_path(script("boss-event", STANDIN_EVENT_FORWARDER)?)
        .path_guard_script(script("boss-path-guard", STANDIN_GUARD)?)
        .checkleft_guard_script(script("boss-checkleft-guard", STANDIN_GUARD)?)
        .run_id(run_id.as_str())
        .lease_id("lease-launch-eligibility")
        .execution_kind(kind.as_str())
        .is_remote(false)
        .build();
    let driver = registry.get(slug).expect("registered driver").clone();
    let provision = async |workspace: &Path| {
        driver
            .provision_workspace_with_kind(workspace, "the brief", &run_id, workspace_kind)
            .await
    };

    // Exhaustive over the registry: a new driver has to say here how one of
    // its runs is provisioned before it can pass.
    match slug {
        // Claude's permission settings are rendered by the worker-settings
        // crate; the driver call itself needs no prior state.
        "claude" => {
            driver.write_permission_config(&input, tmp.path()).await?;
        }
        "codex" => {
            let _homes = crate::test_support::codex_homes_override(&tmp.path().join("homes"));
            fs::create_dir_all(crate::codex::codex_home_for_run(&run_id)?)?;
            driver.write_permission_config(&input, tmp.path()).await?;
        }
        slug if slug == "openrouter" || (slug == "bedrock" && crate::bedrock_opencode_acp_enabled()) => {
            let homes = tmp.path().join("homes");
            let _homes = crate::test_support::opencode_homes_override(&homes);
            fs::create_dir_all(crate::opencode::home::home_for_run(&run_id)?)?;
            driver.write_permission_config(&input, tmp.path()).await?;
        }
        "bedrock" => {
            let _homes = crate::test_support::codex_homes_override(&tmp.path().join("homes"));
            fs::create_dir_all(crate::codex::codex_home_for_run(&run_id)?)?;
            driver.write_permission_config(&input, tmp.path()).await?;
        }
        "grok" => {
            use crate::grok::tests::{env_for_provision, write_fake_auth};
            let auth = tmp.path().join("auth.json");
            write_fake_auth(&auth);
            let _env = env_for_provision(&tmp.path().join("homes"), &auth, true);
            provision(&workspace).await?;
            driver.write_permission_config(&input, tmp.path()).await?;
        }
        "agy" | "agy-3p" => {
            let _env = crate::agy::test_environment::env_for_provision(&tmp.path().join("homes"));
            provision(&workspace).await?;
            driver.write_permission_config(&input, tmp.path()).await?;
        }
        "kiro" => {
            let fixture = crate::kiro::tests::KiroTestFixture::new(None, true);
            // A leased run gets the fixture's repository; a scratch run a
            // plain directory, as dispatch gives it.
            if workspace_kind == ExecutionWorkspaceKind::Cube {
                input.workspace_path = fixture.workspace.clone();
            }
            input.boss_event_path = fixture
                .permission_input(&run_id, WorkerKind::Standard, false)
                .boss_event_path;
            provision(&input.workspace_path).await?;
            driver.write_permission_config(&input, tmp.path()).await?;
        }
        other => panic!("driver {other:?} has no launch setup in this test"),
    }
    Ok(())
}

async fn assert_eligible_kinds_launch(slug: &'static str) {
    let registry = DriverRegistry::default();
    for kind in ExecutionKind::ALL {
        if is_eligible(&registry, slug, kind) {
            let launched = launch(&registry, slug, kind).await;
            assert!(
                launched.is_ok(),
                "{slug} is eligible for {kind} but its launch configuration refuses it: {:#}",
                launched.unwrap_err()
            );
        }
    }
}

#[tokio::test]
async fn every_eligible_driver_accepts_the_launch() {
    for slug in DriverRegistry::default().slugs() {
        assert_eligible_kinds_launch(slug).await;
    }
}

#[tokio::test]
async fn codex_harness_bedrock_accepts_every_eligible_launch() {
    let _harness = crate::test_support::bedrock_opencode_override(false);
    assert_eligible_kinds_launch("bedrock").await;
}

/// The opencode launcher accepts standard coding workers only, and
/// eligibility says exactly the same, so it keeps all of its coding work.
#[tokio::test]
async fn opencode_bedrock_is_eligible_exactly_where_it_launches() {
    let _harness = crate::test_support::bedrock_opencode_override(true);
    let registry = DriverRegistry::default();
    for kind in ExecutionKind::ALL {
        let standard = worker_kind_for_execution(kind) == WorkerKind::Standard;
        assert_eq!(is_eligible(&registry, "bedrock", kind), standard, "{kind}");
        match launch(&registry, "bedrock", kind).await {
            Ok(()) => assert!(standard, "{kind} launched on a restricted posture"),
            Err(error) => {
                assert!(!standard, "{kind}: {error:#}");
                assert!(
                    error.to_string().contains("supports standard coding workers only"),
                    "{kind}: {error:#}"
                );
            }
        }
    }
}

#[test]
fn disabling_the_gate_restores_the_previous_eligibility() {
    let _harness = crate::test_support::bedrock_opencode_override(true);
    let _gate = crate::test_support::restricted_posture_gate_override(false);
    assert!(is_eligible(
        &DriverRegistry::default(),
        "bedrock",
        &ExecutionKind::Progression
    ));
}

#[tokio::test]
async fn openrouter_eligibility_matches_launch_with_either_restricted_posture_gate_state() {
    for enabled in [false, true] {
        let _gate = crate::test_support::restricted_posture_gate_override(enabled);
        let registry = DriverRegistry::default();
        for kind in ExecutionKind::ALL {
            let standard = worker_kind_for_execution(kind) == WorkerKind::Standard;
            assert_eq!(is_eligible(&registry, "openrouter", kind), standard, "{kind}");
            assert_eq!(launch(&registry, "openrouter", kind).await.is_ok(), standard, "{kind}");
        }
        let _off = crate::test_support::openrouter::enabled(false);
        assert!(!is_eligible(
            &registry,
            "openrouter",
            &ExecutionKind::ChoreImplementation
        ));
    }
}
