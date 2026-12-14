use super::super::*;

// ── PR_REDIRECT_GUARD_COMMAND execution tests ─────────────────────────
//
// These tests actually run the PR redirect guard script (via `sh -c`) to
// verify that it blocks direct VCS push commands and GH PR creation while
// allowing cube pr create/update.

/// Run the PR redirect guard against a simulated Bash tool_input payload
/// and return the `decision` field from its JSON output.
fn run_pr_redirect_guard(bash_command: &str) -> String {
    use std::io::Write as _;
    let stdin_payload = serde_json::json!({
        "tool_input": {"command": bash_command}
    })
    .to_string();

    let mut child = std::process::Command::new("sh")
        .arg("-c")
        .arg(PR_REDIRECT_GUARD_COMMAND)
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
            "PR redirect guard produced invalid JSON for command {:?}: {e}\nstdout={stdout}\nstderr={}",
            bash_command,
            String::from_utf8_lossy(&out.stderr),
        )
    });
    parsed["decision"].as_str().unwrap_or("missing").to_owned()
}

// --- PR redirect guard: must BLOCK ---

#[test]
fn pr_redirect_blocks_gh_pr_create() {
    let decision = run_pr_redirect_guard("gh pr create --title 'My PR' --body 'content'");
    assert_eq!(decision, "block", "guard must block gh pr create");
}

#[test]
fn pr_redirect_blocks_gh_pr_create_with_git_dir_prefix() {
    let decision = run_pr_redirect_guard("GIT_DIR=.jj/repo/store/git gh pr create --title 'x'");
    assert_eq!(
        decision, "block",
        "guard must block gh pr create even with a GIT_DIR= env prefix"
    );
}

#[test]
fn pr_redirect_blocks_jj_git_push_with_allow_new() {
    let decision = run_pr_redirect_guard("jj git push -b boss/exec_abc --allow-new");
    assert_eq!(decision, "block", "guard must block jj git push --allow-new");
}

#[test]
fn pr_redirect_blocks_jj_git_push_without_allow_new() {
    let decision = run_pr_redirect_guard("jj git push -b boss/exec_abc");
    assert_eq!(
        decision, "block",
        "guard must block jj git push even without --allow-new"
    );
}

#[test]
fn pr_redirect_blocks_git_push() {
    let decision = run_pr_redirect_guard("git push origin boss/exec_abc");
    assert_eq!(decision, "block", "guard must block bare git push");
}

#[test]
fn pr_redirect_blocks_gh_pr_create_in_compound_command() {
    let decision = run_pr_redirect_guard(r#"jj describe -m "my change" && gh pr create --title 'x'"#);
    assert_eq!(decision, "block", "guard must block gh pr create in a compound command");
}

#[test]
fn pr_redirect_blocks_jj_git_push_in_compound_command() {
    let decision = run_pr_redirect_guard(r#"jj describe -m "my change" && jj git push -b boss/exec_abc --allow-new"#);
    assert_eq!(decision, "block", "guard must block jj git push in a compound command");
}

// --- PR redirect guard: must APPROVE ---

#[test]
fn pr_redirect_approves_cube_pr_create() {
    let decision = run_pr_redirect_guard("cube pr create --branch boss/exec_abc --title 'x'");
    assert_eq!(decision, "approve", "guard must allow cube pr create");
}

#[test]
fn pr_redirect_approves_cube_pr_update() {
    let decision = run_pr_redirect_guard("cube pr update --branch boss/exec_abc");
    assert_eq!(decision, "approve", "guard must allow cube pr update");
}

#[test]
fn pr_redirect_approves_jj_git_fetch() {
    let decision = run_pr_redirect_guard("jj git fetch");
    assert_eq!(decision, "approve", "guard must allow jj git fetch");
}

#[test]
fn pr_redirect_approves_jj_describe_with_jj_git_push_in_message() {
    let decision = run_pr_redirect_guard(r#"jj describe -m "fix: stop using jj git push for PRs""#);
    assert_eq!(
        decision, "approve",
        "guard must NOT block jj describe when the phrase is in the commit message",
    );
}

#[test]
fn pr_redirect_approves_jj_bookmark_create() {
    let decision = run_pr_redirect_guard("jj bookmark create boss/exec_abc -r @");
    assert_eq!(decision, "approve", "guard must allow jj bookmark create");
}

#[test]
fn pr_redirect_approves_echo_with_jj_git_push_phrase() {
    let decision = run_pr_redirect_guard(r#"echo "jj git push is now blocked""#);
    assert_eq!(decision, "approve", "echo with jj git push phrase must not be blocked");
}

/// Run the PR redirect guard and return the block `reason`.
fn run_pr_redirect_guard_reason(bash_command: &str, revision: bool) -> String {
    use std::io::Write as _;
    let stdin_payload = serde_json::json!({
        "tool_input": {"command": bash_command}
    })
    .to_string();

    let mut child = std::process::Command::new("sh");
    child.arg("-c").arg(PR_REDIRECT_GUARD_COMMAND);
    if revision {
        child.env(PR_REDIRECT_REVISION_ENV, "1");
    }
    let mut child = child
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
            "PR redirect guard produced invalid JSON for command {:?}: {e}\nstdout={stdout}\nstderr={}",
            bash_command,
            String::from_utf8_lossy(&out.stderr),
        )
    });
    parsed["reason"].as_str().unwrap_or("").to_owned()
}

#[test]
fn pr_redirect_ordinary_reason_recommends_cube_pr_create() {
    let reason = run_pr_redirect_guard_reason("gh pr create --title x --body y", false);
    assert!(
        reason.contains("CUBE_BIN") && reason.contains("pr create --branch"),
        "ordinary redirect must recommend cube pr create, got: {reason}",
    );
    assert!(
        !reason.contains("propose followup-task"),
        "ordinary redirect must not send a non-revision worker to followup-task, got: {reason}",
    );
}

#[test]
fn pr_redirect_revision_reason_routes_blocking_work_to_prerequisite_and_later_work_to_followup() {
    let reason = run_pr_redirect_guard_reason("gh pr create --title x --body y", true);
    assert!(
        reason.contains("BOSS_BIN")
            && reason.contains("propose done --outcome blocked")
            && reason.contains("--summary")
            && reason.contains("Otherwise report the dependency")
            && reason.contains("--answer-type create-prerequisite-task")
            && reason.contains("--prerequisite-name")
            && reason.contains("--prerequisite-brief")
            && reason.contains("non-blocking work"),
        "revision redirect must route blocking work to create-prerequisite-task, got: {reason}",
    );
    assert!(
        reason.contains("BOSS_BIN")
            && reason.contains("propose followup-task --name")
            && reason.contains("--description")
            && reason.contains("--rationale"),
        "revision redirect must show the followup-task invocation, got: {reason}",
    );
    assert!(
        reason.contains("pr update --branch"),
        "revision redirect must point at cube pr update, got: {reason}",
    );
    assert!(
        !reason.contains("pr create --branch"),
        "revision redirect must not recommend cube pr create, got: {reason}",
    );
    assert!(
        reason.contains("A revision never opens a new PR"),
        "revision redirect must say a revision never opens a new PR, got: {reason}",
    );
}

// --- Direct GitHub merge mutations: must BLOCK and redirect to the engine ---

#[test]
fn pr_redirect_blocks_direct_gh_pr_merge_and_graphql_enqueue_mutations() {
    for cmd in [
        "gh pr merge 42 --auto --squash",
        "gh pr merge https://github.com/spinyfin/mono/pull/42 --auto --squash --match-head-commit abcdef",
        "gh -R spinyfin/mono pr merge 42 --auto --squash",
        "gh --repo spinyfin/mono pr merge 42 --squash",
        "gh --repo=spinyfin/mono pr merge 42",
        "GIT_DIR=.jj/repo/store/git gh pr merge 42 --auto",
        r#"echo ok && gh pr merge 42 --auto --squash"#,
        r#"gh api graphql -f query='mutation($id: ID!, $head: GitObjectID!) { enqueuePullRequest(input: {pullRequestId: $id, expectedHeadOid: $head}) { mergeQueueEntry { id enqueuedAt } } }' -f id='PR_1' -f head='abc'"#,
        r#"gh api graphql -f query='mutation($id: ID!) { enablePullRequestAutoMerge(input: {pullRequestId: $id}) { pullRequest { id } } }'"#,
        r#"gh api graphql -f query='mutation($id: ID!) { disablePullRequestAutoMerge(input: {pullRequestId: $id}) { clientMutationId } }'"#,
        r#"gh api graphql -f query='mutation($id: ID!) { dequeuePullRequest(input: {id: $id}) { clientMutationId } }'"#,
        "gh api -X PUT repos/spinyfin/mono/pulls/42/merge -f merge_method=squash",
    ] {
        let decision = run_pr_redirect_guard(cmd);
        assert_eq!(decision, "block", "guard must block direct merge mutation: {cmd}");
        let reason = run_pr_redirect_guard_reason(cmd, true);
        assert!(
            reason.contains("Workers must not run GitHub merge mutations directly")
                && reason.contains("propose done --outcome delivered")
                && reason.contains("BOSS_BIN"),
            "merge mutation block must redirect to the engine merge path, got: {reason}",
        );
    }
}

#[test]
fn pr_redirect_allows_read_only_gh_and_prose_mentioning_merge_mutations() {
    for cmd in [
        "gh pr view 42 --json headRefOid,mergeable,mergeStateStatus",
        "gh pr checks 42 -R spinyfin/mono --watch",
        "gh api repos/spinyfin/mono/commits/abcdef/status",
        r#"gh api graphql -f query='query($id: ID!) { node(id: $id) { ... on PullRequest { headRefOid mergeQueueEntry { id enqueuedAt } } } }' -f id='PR_1'"#,
        r#"jj describe -m "never run gh pr merge or enqueuePullRequest directly""#,
        r#"echo "gh pr merge and enablePullRequestAutoMerge are blocked""#,
    ] {
        let decision = run_pr_redirect_guard(cmd);
        assert_eq!(decision, "approve", "guard must allow non-mutating command: {cmd}");
    }
}

#[test]
fn pr_redirect_blocks_merge_command_shell_and_option_forms() {
    for command in [
        "gh pr checks 42\ngh pr merge 42 --auto",
        "gh pr view 42;gh pr merge 42",
        "env GH_PROMPT_DISABLED=1 gh pr merge 42",
        "gh pr -R spinyfin/mono merge 42",
        "gh pr --repo spinyfin/mono merge 42",
        "gh api graphql -f 'query=mutation { mergePullRequest(input:{pullRequestId: \"id\"}) { clientMutationId } }'",
        "gh api -XPUT repos/o/r/pulls/42/merge",
        "gh api -X=PUT repos/o/r/pulls/42/merge",
        "gh api --method=PUT repos/o/r/pulls/42/merge",
        "gh api repos/o/r/pulls/42/merge -fsha=head",
    ] {
        assert_eq!(run_pr_redirect_guard(command), "block", "{command}");
    }
    for method in ["-X GET", "-XGET", "-X=GET", "--method GET", "--method=GET"] {
        let command = format!("gh api {method} repos/o/r/pulls/42/merge -f sha=head");
        assert_eq!(run_pr_redirect_guard(&command), "approve", "{command}");
    }
}

#[test]
fn pr_redirect_blocks_shell_keyword_heredoc_and_variable_pr_merge_shapes() {
    for command in [
        "if true; then gh pr merge 42 --auto; fi",
        "for p in 42; do gh pr merge $p; done",
        "gh api graphql -F query=@- <<'EOF'\nmutation { enqueuePullRequest(input: {pullRequestId: \"PR_1\"}) { mergeQueueEntry { id } } }\nEOF",
        "gh api -X PUT repos/o/r/pulls/$PR/merge",
        "gh api -X PUT repos/o/r/pulls/${PR}/merge",
    ] {
        assert_eq!(
            run_pr_redirect_guard(command),
            "block",
            "guard must block merge command shape: {command}"
        );
    }
}

#[test]
fn pr_redirect_merge_kill_switch_approves_merge_commands_while_keeping_push_blocked() {
    use std::io::Write as _;

    let run_with_flags = |bash_command: &str, flags_path: &std::path::Path| -> String {
        let stdin_payload = serde_json::json!({
            "tool_input": {"command": bash_command}
        })
        .to_string();
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg(PR_REDIRECT_GUARD_COMMAND)
            .env("BOSS_FEATURE_FLAGS_PATH", flags_path)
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
                "guard produced invalid JSON for {bash_command:?}: {e}\nstdout={stdout}\nstderr={}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        parsed["decision"].as_str().unwrap_or("missing").to_owned()
    };

    let tmp = tempfile::TempDir::new().unwrap();
    let flags_path = tmp.path().join("feature-flags.toml");

    // Kill switch OFF: direct merge commands are approved again, while bare push/create stay blocked.
    std::fs::write(&flags_path, "worker_merge_engine_handoff = false\n").unwrap();
    for merge_cmd in [
        "gh pr merge 42 --auto --squash",
        r#"gh api graphql -f query='mutation { enqueuePullRequest(input: {pullRequestId: "PR_1"}) { mergeQueueEntry { id } } }'"#,
        "gh api -X PUT repos/o/r/pulls/42/merge",
    ] {
        assert_eq!(
            run_with_flags(merge_cmd, &flags_path),
            "approve",
            "kill switch off must approve: {merge_cmd}"
        );
    }
    assert_eq!(
        run_with_flags("gh pr merge 42 && git push origin main", &flags_path),
        "block",
        "bare git push must stay blocked even when merge handoff flag is off"
    );
    assert_eq!(
        run_with_flags("gh pr create --title x --body y", &flags_path),
        "block",
        "gh pr create must stay blocked even when merge handoff flag is off"
    );

    // Kill switch ON: direct merge commands are blocked again.
    std::fs::write(&flags_path, "worker_merge_engine_handoff = true\n").unwrap();
    assert_eq!(
        run_with_flags("gh pr merge 42 --auto --squash", &flags_path),
        "block",
        "kill switch on must block direct merge commands"
    );
}
