//! Workspace steering configuration-integrity tests for `KiroDriver`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

use super::home::{KiroRuntimeState, control_dir_for_run, dump_dir_for_run};
use super::integrity::{
    INTEGRITY_MANIFEST_FILENAME, read_manifest, verify_merged_configuration_dump, verify_pre_handshake,
};
use super::tests::{
    KiroTestFixture, assert_python_gate_rejects, execute_spawn_plan, git_track_all_and_commit, path_to_file_uri,
    populate_ready_session_artifacts, python_gate_output, python_gate_rejects_dump_items,
};
use super::{KIRO_SONNET_MODEL, KiroDriver};
use crate::{AgentDriver, SettingsLogCheck, SpawnRequest, WorkerKind, initial_prompt};

fn resolve_test_jj_bin() -> PathBuf {
    let raw = std::env::var_os("BOSS_JJ_BIN").expect("Bazel driver_test must set BOSS_JJ_BIN");
    fs::canonicalize(PathBuf::from(raw)).expect("canonicalize BOSS_JJ_BIN")
}

fn run_jj(jj_bin: &Path, cwd: &Path, args: &[&str]) {
    let output = Command::new(jj_bin)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .args(["--no-pager", "--color=never"])
        .args(["--config", "user.name=\"Boss Fixture\""])
        .args(["--config", "user.email=\"fixture@example.test\""])
        .args(args)
        .output()
        .expect("invoke jj in test");
    assert!(
        output.status.success(),
        "jj {args:?} in {} failed ({}): {}",
        cwd.display(),
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn overwrite_dump_steering_items(run_id: &str, session_id: &str, items: Vec<Value>) {
    let dump_path = dump_dir_for_run(run_id)
        .unwrap()
        .join(session_id)
        .join("0001-1796325728490.json");
    let mut doc: Value = serde_json::from_slice(&fs::read(&dump_path).unwrap()).unwrap();
    let groups = doc["resolution"]["resources"].as_array_mut().unwrap();
    let steering_group = groups
        .iter_mut()
        .find(|g| g["type"] == "steering")
        .expect("steering group present");
    steering_group["items"] = Value::Array(items);
    fs::write(&dump_path, serde_json::to_vec_pretty(&doc).unwrap()).unwrap();
}

#[tokio::test]
async fn early_compaction_policy_passes_both_gates_and_refuses_overrides() {
    let fx = KiroTestFixture::new(None, true);
    let driver = KiroDriver::default().with_early_compaction(true);
    let run = "early-compaction";
    driver.provision_workspace(&fx.workspace, "brief", run).await.unwrap();
    driver
        .write_permission_config(&fx.permission_input(run, WorkerKind::Standard, false), fx._temp.path())
        .await
        .unwrap();
    let session = populate_ready_session_artifacts(run, KIRO_SONNET_MODEL, Some("high"));
    let control = control_dir_for_run(run).unwrap();
    let manifest = read_manifest(&control.join(INTEGRITY_MANIFEST_FILENAME)).unwrap();
    let settings: Value =
        serde_json::from_slice(&fs::read(manifest.kiro_home.join("settings/cli.json")).unwrap()).unwrap();
    assert_eq!(settings, super::compaction::cli_settings(true));
    assert!(verify_merged_configuration_dump(&manifest, &session).unwrap());
    let output = python_gate_output(&control, &manifest);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    fs::write(
        manifest.kiro_home.join("settings/cli.json"),
        super::profile::CLI_SETTINGS_JSON,
    )
    .unwrap();
    assert!(verify_pre_handshake(&manifest).is_err());
    assert_python_gate_rejects(&control, &manifest, "digest");
}

#[tokio::test]
async fn nested_repo_tracked_agents_md_files_pass_rust_python_and_real_launcher() {
    let fx = KiroTestFixture::new(Some("newer_version"), true);
    let nested_app = fx.workspace.join("tools/boss/app-macos/AGENTS.md");
    let nested_spaced = fx.workspace.join("packages/sub dir/AGENTS.md");
    let nested_claude = fx.workspace.join("tools/boss/app-macos/CLAUDE.md");
    fs::create_dir_all(nested_app.parent().unwrap()).unwrap();
    fs::create_dir_all(nested_spaced.parent().unwrap()).unwrap();
    fs::write(&nested_app, "# macOS app instructions\n").unwrap();
    fs::write(&nested_spaced, "# Spaced package instructions\n").unwrap();
    // CLAUDE.md may legitimately sit alongside AGENTS.md in tracked subdirectories.
    fs::write(
        &nested_claude,
        "# Claude instructions (not loaded as steering by Kiro)\n",
    )
    .unwrap();
    git_track_all_and_commit(&fx.workspace, "add nested AGENTS.md files");

    let driver = KiroDriver::default();
    let run_id = "run-nested-agents-ok";
    let secret_brief = "NESTED_AGENTS_BRIEF_OK_7104";

    // 1. Unit parity check across Rust and Python before full PTY launch:
    let unit_run = "run-nested-agents-unit";
    let unit_state = driver
        .provision_workspace(&fx.workspace, "brief", unit_run)
        .await
        .unwrap()
        .unwrap();
    driver
        .write_permission_config(
            &fx.permission_input(unit_run, WorkerKind::Standard, false),
            fx._temp.path(),
        )
        .await
        .unwrap();
    let unit_sess = populate_ready_session_artifacts(unit_run, KIRO_SONNET_MODEL, Some("high"));
    let unit_ctrl = control_dir_for_run(unit_run).unwrap();
    let unit_manifest = read_manifest(&unit_ctrl.join(INTEGRITY_MANIFEST_FILENAME)).unwrap();
    assert_eq!(
        verify_pre_handshake(&unit_manifest).unwrap(),
        SettingsLogCheck::ConsistentSoFar
    );
    assert!(verify_merged_configuration_dump(&unit_manifest, &unit_sess).unwrap());
    let py_out = python_gate_output(&unit_ctrl, &unit_manifest);
    assert!(
        py_out.status.success(),
        "python gate stderr: {}",
        String::from_utf8_lossy(&py_out.stderr)
    );
    driver
        .teardown_workspace(Some(&fx.workspace), unit_run, Some(&unit_state))
        .await
        .unwrap();

    // 2. Full end-to-end PTY launch against stand-in Kiro 3.8.2 emitting nested steering URIs:
    // A leased workspace has one owner at a time; finish the parity run first.
    let state = driver
        .provision_workspace(&fx.workspace, secret_brief, run_id)
        .await
        .unwrap()
        .unwrap();
    let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();
    driver
        .write_permission_config(
            &fx.permission_input(run_id, WorkerKind::Standard, false),
            fx._temp.path(),
        )
        .await
        .unwrap();
    let plan = driver.spawn_invocation(
        SpawnRequest::builder()
            .model(KIRO_SONNET_MODEL)
            .effort("low")
            .non_opus_auto_mode(false)
            .run_id(run_id)
            .build(),
    );
    let rules_dest = driver.agent_rules_destination(&fx.workspace, run_id);
    fs::write(&rules_dest, "# Boss worker rules\n").unwrap();
    driver.attest_worker_rules(run_id).unwrap();

    let output = execute_spawn_plan(&plan, &fx.workspace, &[]);
    assert!(
        output.status.success(),
        "expected exit 0 with nested tracked AGENTS.md, got {:?}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let delivery_home = driver.delivery_home(&fx.workspace, run_id);
    assert!(initial_prompt::delivered_marker_present(&delivery_home));
    let delivered = fs::read_to_string(runtime.tmp_dir.join("delivered-prompts.txt")).unwrap();
    assert!(delivered.contains(secret_brief), "{delivered}");
}

#[tokio::test]
async fn secondary_jj_workspace_accepts_tracked_nested_agents_md_and_rejects_unsnapshotted_untracked() {
    let jj_bin = resolve_test_jj_bin();
    let fx = KiroTestFixture::new(Some("newer_version"), true);

    let store_dir = fx._temp.path().join("jj-shared-store");
    let secondary_ws = fx._temp.path().join("jj-cube-lease");
    fs::create_dir_all(&store_dir).unwrap();
    run_jj(
        &jj_bin,
        &store_dir,
        &["--config", "git.colocate=false", "git", "init", "."],
    );
    fs::write(store_dir.join("AGENTS.md"), "# Root instructions\n").unwrap();
    fs::create_dir_all(store_dir.join("tools/boss/app-macos")).unwrap();
    fs::write(
        store_dir.join("tools/boss/app-macos/AGENTS.md"),
        "# Nested app instructions\n",
    )
    .unwrap();
    run_jj(&jj_bin, &store_dir, &["commit", "-m", "seed tracked AGENTS.md"]);
    run_jj(
        &jj_bin,
        &store_dir,
        &[
            "--config",
            "git.colocate=false",
            "workspace",
            "add",
            "--name",
            "mono-agent-831",
            secondary_ws.to_str().unwrap(),
        ],
    );
    assert!(secondary_ws.join(".jj").is_dir());
    assert!(
        !secondary_ws.join(".git").exists(),
        "Cube secondary jj workspaces have no .git at workspace root"
    );

    let driver = KiroDriver::default();
    let ok_run = "run-jj-secondary-ok";
    let ok_brief = "JJ_SECONDARY_BRIEF_OK_3312";
    let state = driver
        .provision_workspace(&secondary_ws, ok_brief, ok_run)
        .await
        .unwrap()
        .unwrap();
    let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();
    let perm = crate::PermissionInput::builder()
        .worker_kind(WorkerKind::Standard)
        .workspace_path(secondary_ws.clone())
        .events_socket_path(fx._temp.path().join("boss-data/events.sock"))
        .boss_event_path(fx._temp.path().join("bin/boss-event"))
        .run_id(ok_run)
        .lease_id("lease-jj-ok")
        .execution_kind("task_implementation")
        .is_remote(false)
        .build();
    driver.write_permission_config(&perm, fx._temp.path()).await.unwrap();
    let plan = driver.spawn_invocation(
        SpawnRequest::builder()
            .model(KIRO_SONNET_MODEL)
            .effort("low")
            .non_opus_auto_mode(false)
            .run_id(ok_run)
            .build(),
    );
    let output = execute_spawn_plan(&plan, &secondary_ws, &[]);
    assert!(
        output.status.success(),
        "secondary jj workspace with nested AGENTS.md must pass: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let delivered = fs::read_to_string(runtime.tmp_dir.join("delivered-prompts.txt")).unwrap();
    assert!(delivered.contains(ok_brief), "{delivered}");

    // Drop an unsnapshotted untracked AGENTS.md into the secondary jj workspace.
    // Because the verifier uses `--ignore-working-copy`, it must reject the file
    // AND leave the jj working-copy tree unsnapshotted.
    let stray = secondary_ws.join("stray/AGENTS.md");
    fs::create_dir_all(stray.parent().unwrap()).unwrap();
    fs::write(&stray, "# Untracked planted steering\n").unwrap();

    let bad_run = "run-jj-secondary-untracked";
    let bad_brief = "JJ_NEVER_DELIVERED_BRIEF_9901";
    let bad_state = driver
        .provision_workspace(&secondary_ws, bad_brief, bad_run)
        .await
        .unwrap()
        .unwrap();
    let bad_runtime = KiroRuntimeState::from_driver_runtime_state(&bad_state).unwrap();
    let bad_perm = crate::PermissionInput::builder()
        .worker_kind(WorkerKind::Standard)
        .workspace_path(secondary_ws.clone())
        .events_socket_path(fx._temp.path().join("boss-data/events.sock"))
        .boss_event_path(fx._temp.path().join("bin/boss-event"))
        .run_id(bad_run)
        .lease_id("lease-jj-bad")
        .execution_kind("task_implementation")
        .is_remote(false)
        .build();
    driver
        .write_permission_config(&bad_perm, fx._temp.path())
        .await
        .unwrap();
    let bad_plan = driver.spawn_invocation(
        SpawnRequest::builder()
            .model(KIRO_SONNET_MODEL)
            .effort("low")
            .non_opus_auto_mode(false)
            .run_id(bad_run)
            .build(),
    );
    let bad_out = execute_spawn_plan(&bad_plan, &secondary_ws, &[]);
    assert_eq!(
        bad_out.status.code(),
        Some(initial_prompt::BRIEF_NOT_DELIVERED_EXIT),
        "stderr={}",
        String::from_utf8_lossy(&bad_out.stderr)
    );
    let delivery_home = driver.delivery_home(&secondary_ws, bad_run);
    let diag = initial_prompt::startup_failure_diagnostics(&delivery_home).unwrap();
    assert!(diag.contains("unexpected steering resource"), "{diag}");
    assert!(diag.contains("stray/AGENTS.md"), "{diag}");
    assert!(!bad_runtime.tmp_dir.join("delivered-prompts.txt").exists());

    // Confirm jj's recorded @ tree still does not track `stray/AGENTS.md`.
    let listed = Command::new(&jj_bin)
        .current_dir(&secondary_ws)
        .stdin(Stdio::null())
        .args(["--ignore-working-copy", "--no-pager", "--color=never", "file", "list"])
        .output()
        .unwrap();
    assert!(listed.status.success());
    let listed_text = String::from_utf8_lossy(&listed.stdout);
    assert!(
        !listed_text.contains("stray/AGENTS.md"),
        "integrity check must never auto-snapshot untracked files into jj: {listed_text}"
    );
}

#[tokio::test]
async fn untracked_out_of_workspace_foreign_layer_and_unexpected_kind_steering_all_fail_loudly() {
    let fx = KiroTestFixture::new(Some("newer_version"), true);
    let nested_tracked = fx.workspace.join("tools/sub/AGENTS.md");
    let tracked_claude = fx.workspace.join("CLAUDE.md");
    let tracked_nested_claude = fx.workspace.join("tools/sub/CLAUDE.md");
    let tracked_doc = fx.workspace.join("docs/guide.md");
    let tracked_lowercase = fx.workspace.join("lower/agents.md");
    fs::create_dir_all(nested_tracked.parent().unwrap()).unwrap();
    fs::create_dir_all(tracked_doc.parent().unwrap()).unwrap();
    fs::create_dir_all(tracked_lowercase.parent().unwrap()).unwrap();
    fs::write(&nested_tracked, "# Tracked nested instructions\n").unwrap();
    fs::write(&tracked_claude, "# Root Claude doc\n").unwrap();
    fs::write(&tracked_nested_claude, "# Nested Claude doc\n").unwrap();
    fs::write(&tracked_doc, "# Regular markdown doc\n").unwrap();
    fs::write(&tracked_lowercase, "# Lowercase agents.md\n").unwrap();
    git_track_all_and_commit(&fx.workspace, "add tracked repo files");

    let outside_agents = fx._temp.path().join("outside-repo/AGENTS.md");
    fs::create_dir_all(outside_agents.parent().unwrap()).unwrap();
    fs::write(&outside_agents, "# Outside workspace steering\n").unwrap();

    // Untracked regular AGENTS.md and untracked symlink pointing at tracked root AGENTS.md:
    let untracked_nested = fx.workspace.join("untracked/AGENTS.md");
    fs::create_dir_all(untracked_nested.parent().unwrap()).unwrap();
    fs::write(&untracked_nested, "# Untracked steering\n").unwrap();

    let untracked_alias_dir = fx.workspace.join("untracked-alias");
    fs::create_dir_all(&untracked_alias_dir).unwrap();
    let untracked_alias = untracked_alias_dir.join("AGENTS.md");
    std::os::unix::fs::symlink(fx.workspace.join("AGENTS.md"), &untracked_alias).unwrap();

    let driver = KiroDriver::default();

    // 1. End-to-end launcher refuses untracked workspace AGENTS.md before brief delivery:
    {
        let e2e_run = "run-e2e-untracked-agents";
        let secret_brief = "UNTRACKED_BRIEF_WITHHELD_8821";
        let state = driver
            .provision_workspace(&fx.workspace, secret_brief, e2e_run)
            .await
            .unwrap()
            .unwrap();
        let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();
        driver
            .write_permission_config(
                &fx.permission_input(e2e_run, WorkerKind::Standard, false),
                fx._temp.path(),
            )
            .await
            .unwrap();
        let plan = driver.spawn_invocation(
            SpawnRequest::builder()
                .model(KIRO_SONNET_MODEL)
                .effort("low")
                .non_opus_auto_mode(false)
                .run_id(e2e_run)
                .build(),
        );
        let out = execute_spawn_plan(&plan, &fx.workspace, &[]);
        assert_eq!(out.status.code(), Some(initial_prompt::BRIEF_NOT_DELIVERED_EXIT));
        let delivery_home = driver.delivery_home(&fx.workspace, e2e_run);
        assert!(!initial_prompt::delivered_marker_present(&delivery_home));
        assert!(initial_prompt::undelivered_marker_present(&delivery_home));
        let diag = initial_prompt::startup_failure_diagnostics(&delivery_home).unwrap();
        assert!(diag.contains("unexpected steering resource"), "{diag}");
        assert!(!runtime.tmp_dir.join("delivered-prompts.txt").exists());
    }

    // Remove the untracked files from disk so we can test individual rejected dump items cleanly,
    // and commit a repo-tracked symlink escaping outside the workspace to verify it is still rejected.
    fs::remove_file(&untracked_nested).unwrap();
    fs::remove_file(&untracked_alias).unwrap();
    let tracked_escape_dir = fx.workspace.join("tracked-escape");
    fs::create_dir_all(&tracked_escape_dir).unwrap();
    let tracked_escape = tracked_escape_dir.join("AGENTS.md");
    std::os::unix::fs::symlink(&outside_agents, &tracked_escape).unwrap();
    git_track_all_and_commit(&fx.workspace, "track escaping symlink");

    // 2. End-to-end launcher also refuses a repo-tracked symlink whose target resolves outside workspace:
    {
        let escape_run = "run-e2e-escaped-symlink";
        driver
            .provision_workspace(&fx.workspace, "ESCAPED_BRIEF_WITHHELD", escape_run)
            .await
            .unwrap();
        driver
            .write_permission_config(
                &fx.permission_input(escape_run, WorkerKind::Standard, false),
                fx._temp.path(),
            )
            .await
            .unwrap();
        let plan = driver.spawn_invocation(
            SpawnRequest::builder()
                .model(KIRO_SONNET_MODEL)
                .effort("low")
                .non_opus_auto_mode(false)
                .run_id(escape_run)
                .build(),
        );
        let out = execute_spawn_plan(&plan, &fx.workspace, &[]);
        assert_eq!(out.status.code(), Some(initial_prompt::BRIEF_NOT_DELIVERED_EXIT));
        let delivery_home = driver.delivery_home(&fx.workspace, escape_run);
        let diag = initial_prompt::startup_failure_diagnostics(&delivery_home).unwrap();
        assert!(diag.contains("unexpected steering resource"), "{diag}");
        assert!(diag.contains("tracked-escape/AGENTS.md"), "{diag}");
    }
}

#[tokio::test]
async fn steering_dump_rejects_untracked_foreign_layer_and_unexpected_kind() {
    let fx = KiroTestFixture::new(Some("newer_version"), true);
    let nested_tracked = fx.workspace.join("tools/sub/AGENTS.md");
    let tracked_claude = fx.workspace.join("CLAUDE.md");
    let tracked_nested_claude = fx.workspace.join("tools/sub/CLAUDE.md");
    let tracked_doc = fx.workspace.join("docs/guide.md");
    let tracked_lowercase = fx.workspace.join("lower/agents.md");
    fs::create_dir_all(nested_tracked.parent().unwrap()).unwrap();
    fs::create_dir_all(tracked_doc.parent().unwrap()).unwrap();
    fs::create_dir_all(tracked_lowercase.parent().unwrap()).unwrap();
    fs::write(&nested_tracked, "# Tracked nested instructions\n").unwrap();
    fs::write(&tracked_claude, "# Root Claude doc\n").unwrap();
    fs::write(&tracked_nested_claude, "# Nested Claude doc\n").unwrap();
    fs::write(&tracked_doc, "# Regular markdown doc\n").unwrap();
    fs::write(&tracked_lowercase, "# Lowercase agents.md\n").unwrap();
    git_track_all_and_commit(&fx.workspace, "add tracked repo files");

    let outside_agents = fx._temp.path().join("outside-repo/AGENTS.md");
    fs::create_dir_all(outside_agents.parent().unwrap()).unwrap();
    fs::write(&outside_agents, "# Outside workspace steering\n").unwrap();

    let tracked_escape_dir = fx.workspace.join("tracked-escape");
    fs::create_dir_all(&tracked_escape_dir).unwrap();
    std::os::unix::fs::symlink(&outside_agents, tracked_escape_dir.join("AGENTS.md")).unwrap();
    git_track_all_and_commit(&fx.workspace, "track escaping symlink");

    // Untracked after the last commit so the dump matrix still sees them as untracked.
    let untracked_nested = fx.workspace.join("untracked/AGENTS.md");
    fs::create_dir_all(untracked_nested.parent().unwrap()).unwrap();
    fs::write(&untracked_nested, "# Untracked steering\n").unwrap();
    let untracked_alias_dir = fx.workspace.join("untracked-alias");
    fs::create_dir_all(&untracked_alias_dir).unwrap();
    let untracked_alias = untracked_alias_dir.join("AGENTS.md");
    std::os::unix::fs::symlink(fx.workspace.join("AGENTS.md"), &untracked_alias).unwrap();

    let driver = KiroDriver::default();
    let run_id = "run-steering-reject-matrix";
    driver
        .provision_workspace(&fx.workspace, "brief", run_id)
        .await
        .unwrap();
    driver
        .write_permission_config(
            &fx.permission_input(run_id, WorkerKind::Standard, false),
            fx._temp.path(),
        )
        .await
        .unwrap();
    let session_id = populate_ready_session_artifacts(run_id, KIRO_SONNET_MODEL, Some("high"));
    let control = control_dir_for_run(run_id).unwrap();
    let manifest = read_manifest(&control.join(INTEGRITY_MANIFEST_FILENAME)).unwrap();
    let ws_canon = fs::canonicalize(&fx.workspace).unwrap();
    let outside_canon = fs::canonicalize(&outside_agents).unwrap();

    let rejected_items: Vec<(&str, Value)> = vec![
        (
            "untracked nested AGENTS.md",
            json!({
                "krn": "krn:workspace:ws:steering/untracked/AGENTS.md",
                "layer": "workspace",
                "standing": {"kind": "active"},
                "readFrom": {"uri": path_to_file_uri(&ws_canon.join("untracked/AGENTS.md"))},
            }),
        ),
        (
            "untracked symlink aliasing tracked root AGENTS.md",
            json!({
                "krn": "krn:workspace:ws:steering/untracked-alias/AGENTS.md",
                "layer": "workspace",
                "standing": {"kind": "active"},
                "readFrom": {"uri": path_to_file_uri(&ws_canon.join("untracked-alias/AGENTS.md"))},
            }),
        ),
        (
            "direct out-of-workspace steering URI in workspace layer",
            json!({
                "krn": "krn:workspace:ws:steering/AGENTS.md",
                "layer": "workspace",
                "standing": {"kind": "active"},
                "readFrom": {"uri": path_to_file_uri(&outside_canon)},
            }),
        ),
        (
            "repo-tracked symlink resolving outside workspace",
            json!({
                "krn": "krn:workspace:ws:steering/tracked-escape/AGENTS.md",
                "layer": "workspace",
                "standing": {"kind": "active"},
                "readFrom": {"uri": path_to_file_uri(&ws_canon.join("tracked-escape/AGENTS.md"))},
            }),
        ),
        (
            "unattested user-local steering resource",
            json!({
                "krn": "krn:user-local::steering/AGENTS.md",
                "layer": "user-local",
                "standing": {"kind": "active"},
                "readFrom": {"uri": path_to_file_uri(&ws_canon.join("AGENTS.md"))},
            }),
        ),
        (
            "global layer steering resource",
            json!({
                "krn": "krn:global::steering/global.md",
                "layer": "global",
                "standing": {"kind": "active"},
                "readFrom": {"uri": path_to_file_uri(&ws_canon.join("AGENTS.md"))},
            }),
        ),
        (
            "user-synced cloud steering resource",
            json!({
                "krn": "krn:user-synced::steering/cloud.md",
                "layer": "user-synced",
                "standing": {"kind": "active"},
                "readFrom": {"uri": path_to_file_uri(&ws_canon.join("AGENTS.md"))},
            }),
        ),
        (
            "organization layer steering resource",
            json!({
                "krn": "krn:organization::steering/org.md",
                "layer": "organization",
                "standing": {"kind": "active"},
                "readFrom": {"uri": path_to_file_uri(&ws_canon.join("AGENTS.md"))},
            }),
        ),
        (
            "unexpected kind: tracked root CLAUDE.md reported as steering",
            json!({
                "krn": "krn:workspace:ws:steering/CLAUDE.md",
                "layer": "workspace",
                "standing": {"kind": "active"},
                "readFrom": {"uri": path_to_file_uri(&ws_canon.join("CLAUDE.md"))},
            }),
        ),
        (
            "unexpected kind: tracked nested CLAUDE.md reported as steering",
            json!({
                "krn": "krn:workspace:ws:steering/tools/sub/CLAUDE.md",
                "layer": "workspace",
                "standing": {"kind": "active"},
                "readFrom": {"uri": path_to_file_uri(&ws_canon.join("tools/sub/CLAUDE.md"))},
            }),
        ),
        (
            "unexpected kind: tracked arbitrary markdown reported as steering",
            json!({
                "krn": "krn:workspace:ws:steering/docs/guide.md",
                "layer": "workspace",
                "standing": {"kind": "active"},
                "readFrom": {"uri": path_to_file_uri(&ws_canon.join("docs/guide.md"))},
            }),
        ),
        (
            "unexpected kind: tracked lowercase agents.md reported as steering",
            json!({
                "krn": "krn:workspace:ws:steering/lower/agents.md",
                "layer": "workspace",
                "standing": {"kind": "active"},
                "readFrom": {"uri": path_to_file_uri(&ws_canon.join("lower/agents.md"))},
            }),
        ),
        (
            "mismatched value.uri on otherwise tracked AGENTS.md",
            json!({
                "krn": "krn:workspace:ws:steering/AGENTS.md",
                "layer": "workspace",
                "standing": {"kind": "active"},
                "readFrom": {"uri": path_to_file_uri(&ws_canon.join("AGENTS.md"))},
                "value": {"uri": path_to_file_uri(&outside_canon)},
            }),
        ),
    ];

    // Rust/Python parity matrix: URI shapes and `value.uri` types that must be
    // rejected identically by both verifiers.
    let root_uri = path_to_file_uri(&ws_canon.join("AGENTS.md"));
    let mut rejected_items = rejected_items;
    for (label, bad_uri) in [
        ("semicolon in uri path", format!("{root_uri};x")),
        ("query in uri", format!("{root_uri}?q=1")),
        ("fragment in uri", format!("{root_uri}#frag")),
        ("backslash in uri", root_uri.replace("/AGENTS.md", "\\AGENTS.md")),
        (
            "dot-dot segment in uri",
            root_uri.replace("/AGENTS.md", "/tools/../AGENTS.md"),
        ),
        (
            "encoded dot-dot segment in uri",
            root_uri.replace("/AGENTS.md", "/tools/%2e%2e/AGENTS.md"),
        ),
        ("encoded NUL in uri", format!("{root_uri}%00")),
        ("foreign host in uri", root_uri.replace("file://", "file://example.com")),
    ] {
        rejected_items.push((
            label,
            json!({
                "krn": "krn:workspace:ws:steering/AGENTS.md",
                "layer": "workspace",
                "standing": {"kind": "active"},
                "readFrom": {"uri": bad_uri},
            }),
        ));
    }
    for (label, bad_value_uri) in [("non-string value.uri", json!(5)), ("null value.uri", Value::Null)] {
        rejected_items.push((
            label,
            json!({
                "krn": "krn:workspace:ws:steering/AGENTS.md",
                "layer": "workspace",
                "standing": {"kind": "active"},
                "readFrom": {"uri": root_uri},
                "value": {"uri": bad_value_uri},
            }),
        ));
    }

    let dump_path = dump_dir_for_run(run_id)
        .unwrap()
        .join(&session_id)
        .join("0001-1796325728490.json");
    for (case_label, item) in &rejected_items {
        overwrite_dump_steering_items(run_id, &session_id, vec![item.clone()]);
        let rust_err = verify_merged_configuration_dump(&manifest, &session_id)
            .expect_err(&format!("Rust verifier must reject {case_label}"));
        let msg = format!("{rust_err:#}");
        assert!(
            msg.contains("unexpected steering resource"),
            "case {case_label} missing expected error wording: {msg}"
        );
    }
    python_gate_rejects_dump_items(
        &control,
        &manifest,
        &dump_path,
        &rejected_items,
        "unexpected steering resource",
    );

    // Confirm baseline with ONLY the legitimate tracked root + nested AGENTS.md passes both verifiers.
    overwrite_dump_steering_items(
        run_id,
        &session_id,
        vec![
            json!({
                "krn": "krn:workspace:ws:steering/AGENTS.md",
                "layer": "workspace",
                "standing": {"kind": "active"},
                "readFrom": {"uri": path_to_file_uri(&ws_canon.join("AGENTS.md"))},
            }),
            json!({
                "krn": "krn:workspace:ws:steering/tools/sub/AGENTS.md",
                "layer": "workspace",
                "standing": {"kind": "active"},
                "readFrom": {"uri": path_to_file_uri(&ws_canon.join("tools/sub/AGENTS.md"))},
            }),
        ],
    );
    assert!(verify_merged_configuration_dump(&manifest, &session_id).unwrap());
    let py_clean = python_gate_output(&control, &manifest);
    assert!(
        py_clean.status.success(),
        "{}",
        String::from_utf8_lossy(&py_clean.stderr)
    );
}
