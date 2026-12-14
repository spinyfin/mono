use super::super::*;
use super::helpers::*;

#[test]
fn revision_implementation_adds_gh_pr_create_guard_to_pre_tool_use() {
    let mut input = sample_input();
    input.execution_kind = "revision_implementation".into();
    let parsed: serde_json::Value = serde_json::from_str(&render_settings_json(&input, &ClaudeDriver)).unwrap();
    let pre = parsed["hooks"]["PreToolUse"]
        .as_array()
        .expect("PreToolUse must be an array");
    // Must have 8 entries: the shim, the deterministic path guard, the
    // shared-source-store guard, always-on boss-launch guard,
    // github-repo-admin guard, the PR redirect guard (all standard workers),
    // the checkleft push guard (local standard worker), and the revision-only
    // gh-pr-create guard.
    assert_eq!(
        pre.len(),
        8,
        "revision_implementation PreToolUse must have shim + path guard + git store guard + boss-launch guard + github-repo-admin guard + PR redirect guard + checkleft push guard + revision pr guard, got {pre:?}",
    );
    // The revision pr-guard is the Bash-matcher entry whose command inspects
    // `cube pr ensure`; both the PR redirect guard and the boss-launch guard are
    // also Bash-matched, so disambiguate by the `ensure` token.
    let revision_pr_guard = pre
        .iter()
        .find(|e| e["hooks"][0]["command"].as_str().unwrap_or("").contains("ensure"))
        .expect("revision PreToolUse must include the revision-specific gh-pr-create guard");
    // Revision guard command must block PR *creation* (gh pr create, cube pr create,
    // deprecated cube pr ensure) while pointing workers at cube pr update.
    let guard_cmd = revision_pr_guard["hooks"][0]["command"].as_str().unwrap_or("");
    assert!(
        guard_cmd.contains("gh") && guard_cmd.contains("pr") && guard_cmd.contains("create"),
        "revision guard must inspect gh pr create / cube pr create: {guard_cmd}",
    );
    assert!(
        guard_cmd.contains("cube") && guard_cmd.contains("ensure"),
        "revision guard must also block the deprecated cube pr ensure: {guard_cmd}",
    );
    assert!(
        guard_cmd.contains("CUBE_BIN") && guard_cmd.contains("pr update"),
        "revision guard block message must point workers at `$CUBE_BIN` pr update: {guard_cmd}",
    );
    assert!(
        guard_cmd.contains("BOSS_BIN")
            && guard_cmd.contains("--summary")
            && guard_cmd.contains("--answer-type create-prerequisite-task")
            && guard_cmd.contains("propose followup-task --name"),
        "revision guard block message must point workers at `$BOSS_BIN` create-prerequisite-task for blocking work and propose followup-task for later work: {guard_cmd}",
    );
    assert!(
        guard_cmd.contains("block"),
        "revision guard must produce a block decision: {guard_cmd}",
    );
    // The PR redirect guard must also be present (all standard workers).
    let pr_redirect_guard = pre
        .iter()
        .find(|e| {
            let cmd = e["hooks"][0]["command"].as_str().unwrap_or("");
            cmd.contains("jj git push")
                && cmd.contains("CUBE_BIN")
                && cmd.contains("pr create")
                && !cmd.contains("ensure")
        })
        .expect("revision PreToolUse must include the PR redirect guard (all standard workers)");
    let redirect_cmd = pr_redirect_guard["hooks"][0]["command"].as_str().unwrap_or("");
    assert!(
        redirect_cmd.contains("CUBE_BIN") && redirect_cmd.contains("pr update"),
        "PR redirect guard block message must mention $CUBE_BIN pr update: {redirect_cmd}",
    );
    assert!(
        redirect_cmd.contains("BOSS_REVISION_WORKER=1"),
        "revision PreToolUse must set BOSS_REVISION_WORKER so the redirect rejection is revision-shaped: {redirect_cmd}",
    );
}

/// A revision worker's `gh pr create` hits the generic PR-redirect guard
/// first. The reason that guard emits (with `BOSS_REVISION_WORKER=1`) must
/// name `propose followup-task`, not `cube pr create`.
#[test]
fn revision_worker_gh_pr_create_redirect_reason_names_followup_task() {
    let mut input = sample_input();
    input.execution_kind = "revision_implementation".into();
    let parsed: serde_json::Value = serde_json::from_str(&render_settings_json(&input, &ClaudeDriver)).unwrap();
    let redirect_cmd = parsed["hooks"]["PreToolUse"]
        .as_array()
        .expect("PreToolUse must be an array")
        .iter()
        .filter_map(|e| e["hooks"][0]["command"].as_str())
        .find(|cmd| {
            cmd.contains("jj git push")
                && cmd.contains("CUBE_BIN")
                && cmd.contains("pr create")
                && !cmd.contains("ensure")
        })
        .expect("revision PreToolUse must include the PR redirect guard")
        .to_owned();
    assert!(
        redirect_cmd.contains("BOSS_REVISION_WORKER=1"),
        "installed redirect command must set the revision env: {redirect_cmd}",
    );

    use std::io::Write as _;
    let stdin_payload = serde_json::json!({
        "tool_input": {"command": "gh pr create --title x --body y"}
    })
    .to_string();
    let mut child = std::process::Command::new("sh")
        .arg("-c")
        .arg(&redirect_cmd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("sh must be available");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(stdin_payload.as_bytes())
        .unwrap();
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!(
            "PR redirect guard produced invalid JSON: {e}\nstdout={stdout}\nstderr={}",
            String::from_utf8_lossy(&out.stderr),
        )
    });
    assert_eq!(
        parsed["decision"].as_str().unwrap_or("missing"),
        "block",
        "gh pr create must still be blocked: {parsed}"
    );
    let reason = parsed["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains("--summary")
            && reason.contains("Otherwise report the dependency")
            && reason.contains("--answer-type create-prerequisite-task")
            && reason.contains("propose followup-task"),
        "revision worker's gh pr create reason must name create-prerequisite-task and propose followup-task, got: {reason}",
    );
    assert!(
        !reason.contains("pr create --branch"),
        "revision worker's gh pr create reason must not recommend cube pr create, got: {reason}",
    );
}

#[test]
fn chore_implementation_has_pr_redirect_guard_but_no_revision_guard() {
    let input = sample_input(); // execution_kind: "chore_implementation"
    let parsed: serde_json::Value = serde_json::from_str(&render_settings_json(&input, &ClaudeDriver)).unwrap();
    let pre = parsed["hooks"]["PreToolUse"]
        .as_array()
        .expect("PreToolUse must be an array");
    // chore: [boss-event shim, deterministic path guard, git store guard, boss-launch guard,
    // github-repo-admin guard, PR redirect guard (all standard workers), checkleft push guard].
    // The revision-only `gh pr create` guard (which blocks `cube pr ensure`) must NOT be present.
    assert_eq!(
        pre.len(),
        7,
        "chore_implementation PreToolUse must have shim + path guard + git store guard + boss-launch guard + github-repo-admin guard + PR redirect guard + checkleft push guard, got {pre:?}",
    );
    assert_eq!(
        pre[0]["matcher"],
        serde_json::Value::String("*".into()),
        "first PreToolUse hook must be the catch-all shim",
    );
    let path_guard = pre[1]["hooks"][0]["command"].as_str().unwrap_or("");
    assert!(
        path_guard.contains("BOSS_DATA_DIR=") && path_guard.contains(PATH_GUARD_SCRIPT_NAME),
        "second PreToolUse hook must be the path guard, got {path_guard}",
    );
    // The PR redirect guard must be present for chore workers.
    let has_pr_redirect_guard = pre.iter().any(|e| {
        let cmd = e["hooks"][0]["command"].as_str().unwrap_or("");
        cmd.contains("jj git push") && cmd.contains("CUBE_BIN") && cmd.contains("pr create")
    });
    assert!(has_pr_redirect_guard, "chore must carry the PR redirect guard: {pre:?}",);
    // No revision-specific guard: nothing inspects `cube ... ensure`.
    for entry in pre {
        let cmd = entry["hooks"][0]["command"].as_str().unwrap_or("");
        assert!(
            !cmd.contains("ensure"),
            "chore must not carry the revision-specific gh-pr-create guard: {cmd}",
        );
    }
}

/// Design and investigation workers are also `WorkerKind::Standard` and must
/// carry the PR redirect guard. The original root cause was a design worker's
/// prelude diverging from the chore/task preludes — pin that cross-prelude
/// invariant here so future drift is caught immediately.
#[test]
fn design_and_investigation_workers_carry_pr_redirect_guard() {
    for execution_kind in ["project_design", "investigation_implementation"] {
        let mut input = sample_input();
        input.execution_kind = execution_kind.into();
        let parsed: serde_json::Value = serde_json::from_str(&render_settings_json(&input, &ClaudeDriver)).unwrap();
        let pre = parsed["hooks"]["PreToolUse"]
            .as_array()
            .unwrap_or_else(|| panic!("{execution_kind}: PreToolUse must be an array"));
        // Must carry the PR redirect guard: the Bash-matcher hook whose
        // command inspects `jj git push` and `cube pr create` (but not
        // `ensure`, which is the revision-only guard).
        let has_pr_redirect_guard = pre.iter().any(|e| {
            let cmd = e["hooks"][0]["command"].as_str().unwrap_or("");
            cmd.contains("jj git push")
                && cmd.contains("CUBE_BIN")
                && cmd.contains("pr create")
                && !cmd.contains("ensure")
        });
        assert!(
            has_pr_redirect_guard,
            "{execution_kind} worker must carry the PR redirect guard: {pre:?}",
        );
        // Must NOT carry the revision-specific guard (which blocks `cube pr ensure`).
        let has_revision_guard = pre
            .iter()
            .any(|e| e["hooks"][0]["command"].as_str().unwrap_or("").contains("ensure"));
        assert!(
            !has_revision_guard,
            "{execution_kind} worker must not carry the revision-specific guard: {pre:?}",
        );
    }
}

/// Every worker session — regardless of kind — must carry a PreToolUse
/// guard that blocks *launching Boss itself*: the macOS app, its bundled
/// engine, or an app-macos test that can spawn the real app. `bazel build`
/// must stay allowed. The guard is a Bash-matcher inline-Python decision
/// hook (distinct from the revision gh-pr-create Bash guard).
#[test]
fn every_worker_blocks_launching_boss_in_pre_tool_use() {
    use boss_protocol::ExecutionKind;
    for kind in ExecutionKind::ALL {
        let kind = kind.as_str();
        let mut input = sample_input();
        input.execution_kind = kind.into();
        let parsed: serde_json::Value = serde_json::from_str(&render_settings_json(&input, &ClaudeDriver)).unwrap();
        let pre = parsed["hooks"]["PreToolUse"]
            .as_array()
            .expect("PreToolUse must be an array");
        // Disambiguate from the gh-pr-create guard by content.
        let guard = pre
            .iter()
            .find(|e| {
                let c = e["hooks"][0]["command"].as_str().unwrap_or("");
                c.contains("Boss.app") && c.contains("app-macos")
            })
            .unwrap_or_else(|| panic!("{kind} PreToolUse must include a boss-launch guard"));
        assert_eq!(
            guard["matcher"], "Bash",
            "{kind} boss-launch guard must match the Bash tool",
        );
        let cmd = guard["hooks"][0]["command"].as_str().unwrap_or("");
        // Covers app launch (open / bundle binary / bundle id), the engine
        // binary by basename, bazel run of an app-macos target, and swift
        // run — and blocks.
        assert!(
            cmd.contains("Boss.app")
                && cmd.contains("dev.spinyfin.bossmacapp")
                && cmd.contains("app-macos")
                && cmd.contains("'swift'")
                && cmd.contains("block"),
            "{kind} boss-launch guard must block app/engine/run launches: {cmd}",
        );
        // `bazel test` / `swift test` run the app-macos unit suite, which
        // has no test_host, and must stay allowed. The guard only ever
        // inspects a group whose second token is `run`.
        assert!(
            cmd.contains("rest[1]=='run'"),
            "{kind} boss-launch guard must key on `run`, never on test: {cmd}",
        );
    }
}

/// Defense-in-depth: even if `execution_kind` is wrong (e.g. a revision
/// re-dispatched as `task_implementation` due to a bug), the guard fires
/// as long as `task_kind == "revision"`.  This ensures the structural
/// invariant holds regardless of execution-kind derivation errors.
#[test]
fn revision_task_kind_adds_gh_pr_create_guard_even_with_wrong_execution_kind() {
    let mut input = sample_input();
    // Simulate the bug scenario: execution_kind was mis-derived as
    // task_implementation but the task itself is a revision.
    input.execution_kind = "task_implementation".into();
    input.task_kind = Some("revision".into());

    let parsed: serde_json::Value = serde_json::from_str(&render_settings_json(&input, &ClaudeDriver)).unwrap();
    let pre = parsed["hooks"]["PreToolUse"]
        .as_array()
        .expect("PreToolUse must be an array");

    // shim + path guard + git store guard + boss-launch guard + github-repo-admin guard
    // + PR redirect guard (all standard) + checkleft push guard + revision-specific pr guard = 8 total
    assert_eq!(
        pre.len(),
        8,
        "revision task_kind must add the revision pr guard on top of the PR redirect guard \
         (shim + path guard + git store guard + boss-launch guard + github-repo-admin guard + \
         PR redirect guard + checkleft push guard + revision pr guard) even when execution_kind is wrong, got {pre:?}",
    );
    // The revision-specific guard blocks `cube pr ensure` — find it by that token.
    let revision_pr_guard = pre
        .iter()
        .find(|e| e["hooks"][0]["command"].as_str().unwrap_or("").contains("ensure"))
        .expect("revision task_kind must include the revision-specific gh-pr-create guard");
    let guard_cmd = revision_pr_guard["hooks"][0]["command"].as_str().unwrap_or("");
    assert!(
        guard_cmd.contains("block"),
        "revision guard must produce a block decision: {guard_cmd}",
    );
}

// ── experiment guards layered onto the PreToolUse array ───────────────

fn pre_tool_use_for(input: &WorkerSetupInput, options: &crate::driver::LaunchOptions) -> Vec<serde_json::Value> {
    let parsed: serde_json::Value =
        serde_json::from_str(&render_settings_json_with_options(input, &ClaudeDriver, options)).unwrap();
    parsed["hooks"]["PreToolUse"]
        .as_array()
        .expect("PreToolUse array")
        .clone()
}

fn matchers_and_commands(pre: &[serde_json::Value]) -> Vec<(String, String)> {
    pre.iter()
        .map(|e| {
            (
                e["matcher"].as_str().unwrap_or_default().to_owned(),
                e["hooks"][0]["command"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

#[test]
fn experiment_guards_append_after_every_existing_hook_and_leave_them_untouched() {
    let input = sample_input();
    let baseline = pre_tool_use_for(&input, &crate::driver::LaunchOptions::default());
    assert_eq!(baseline.len(), 7, "default options keep today's chore composition");

    let both = crate::driver::LaunchOptions {
        ranged_reads: true,
        ci_watch_guard: true,
        ..crate::driver::LaunchOptions::default()
    };
    let layered = pre_tool_use_for(&input, &both);
    assert_eq!(layered.len(), baseline.len() + 2);
    assert_eq!(
        &layered[..baseline.len()],
        &baseline[..],
        "existing hooks, in order, unchanged"
    );

    let extra = matchers_and_commands(&layered[baseline.len()..]);
    assert!(
        extra
            .iter()
            .any(|(m, c)| m == "Read" && c.contains("boss-read-range-guard")),
        "{extra:?}"
    );
    assert!(
        extra
            .iter()
            .any(|(m, c)| m == "Bash" && c.contains("boss-ci-watch-guard")),
        "{extra:?}"
    );
}

#[test]
fn each_experiment_guard_is_added_alone_by_its_own_option() {
    let input = sample_input();
    let reads = pre_tool_use_for(
        &input,
        &crate::driver::LaunchOptions {
            ranged_reads: true,
            ..crate::driver::LaunchOptions::default()
        },
    );
    assert_eq!(reads.len(), 8);
    let ci = pre_tool_use_for(
        &input,
        &crate::driver::LaunchOptions {
            ci_watch_guard: true,
            ..crate::driver::LaunchOptions::default()
        },
    );
    assert_eq!(ci.len(), 8);
}

#[test]
fn experiment_guards_compose_with_the_revision_guards() {
    let mut input = sample_input();
    input.execution_kind = "revision_implementation".into();
    let both = crate::driver::LaunchOptions {
        ranged_reads: true,
        ci_watch_guard: true,
        ..crate::driver::LaunchOptions::default()
    };
    assert_eq!(
        pre_tool_use_for(&input, &both).len(),
        10,
        "8 revision hooks + the two experiment guards"
    );
}

#[test]
fn a_non_standard_worker_never_gets_an_experiment_guard() {
    let both = crate::driver::LaunchOptions {
        ranged_reads: true,
        ci_watch_guard: true,
        ..crate::driver::LaunchOptions::default()
    };
    let mut input = sample_input();
    input.worker_kind = WorkerKind::Reviewer;
    let plain = pre_tool_use_for(&input, &crate::driver::LaunchOptions::default());
    assert_eq!(pre_tool_use_for(&input, &both), plain);
}
