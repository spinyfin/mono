use super::super::*;
use super::helpers::*;
use crate::driver::LaunchOptions;
use crate::driver::claude::{
    EXPLORATION_SUBAGENT_MODEL, EXPLORATION_SUBAGENT_NAME, EXPLORATION_SUBAGENT_TOOLS,
    render_exploration_subagent_definition,
};

fn treated() -> LaunchOptions {
    LaunchOptions {
        exploration_subagent: true,
        ..LaunchOptions::default()
    }
}

#[test]
fn treated_claude_standard_worker_writes_haiku_subagent_definition_under_gitignored_claude_dir() {
    let _shared = lock_shared_settings_dir();
    let _home = ClaudeConfigGuard::new();
    let dir = TempDir::new().unwrap();
    let input = WorkerSetupInput {
        workspace_path: dir.path().to_path_buf(),
        ..sample_input()
    };
    let agent_path = exploration_subagent_path(dir.path());

    // Untreated (default / control) writes no agent definition.
    let untreated = write_workspace_files(&input, &ClaudeDriver).unwrap();
    assert!(!agent_path.exists(), "untreated launch must not write the agent file");
    assert_eq!(std::fs::read_to_string(&untreated.gitignore_path).unwrap(), "*\n");

    // Treated Claude Standard worker writes `.claude/agents/boss-explorer.md`.
    let written = write_workspace_files_with_options(&input, &ClaudeDriver, &treated()).unwrap();
    assert!(
        agent_path.exists(),
        "treated Claude Standard launch must write agent file"
    );
    assert_eq!(std::fs::read_to_string(&written.gitignore_path).unwrap(), "*\n");

    let contents = std::fs::read_to_string(&agent_path).unwrap();
    assert_eq!(contents, render_exploration_subagent_definition());
    assert!(contents.contains(&format!("name: {EXPLORATION_SUBAGENT_NAME}")));
    assert!(contents.contains(&format!("model: {EXPLORATION_SUBAGENT_MODEL}")));
    assert!(contents.contains(&format!("tools: {EXPLORATION_SUBAGENT_TOOLS}")));
    crate::prose_vocabulary::assert_no_forbidden_prose("exploration subagent definition", &contents);
}

#[test]
fn non_standard_claude_workers_and_other_drivers_never_write_the_subagent_definition() {
    let _shared = lock_shared_settings_dir();
    let _home = ClaudeConfigGuard::new();
    let dir = TempDir::new().unwrap();
    let agent_path = exploration_subagent_path(dir.path());

    for kind in WorkerKind::ALL {
        if matches!(kind, WorkerKind::Standard) {
            continue;
        }
        let mut input = sample_input();
        input.workspace_path = dir.path().to_path_buf();
        input.worker_kind = kind.clone();
        write_workspace_files_with_options(&input, &ClaudeDriver, &treated()).unwrap();
        assert!(
            !agent_path.exists(),
            "{kind:?} must never receive the exploration subagent"
        );
    }

    use crate::driver::test_support::{StubDriver, stub_descriptor};
    use crate::driver::{Capability, CapabilitySet};
    let mut descriptor = stub_descriptor();
    descriptor.name = "codex";
    descriptor.config_dir = ".codex";
    descriptor.agent_rules_filename = "AGENTS.md";
    let stub = StubDriver::new(descriptor, CapabilitySet::new([Capability::Spawn]));
    let input = WorkerSetupInput {
        workspace_path: dir.path().to_path_buf(),
        ..sample_input()
    };
    write_workspace_files_with_options(&input, &stub, &treated()).unwrap();
    assert!(
        !agent_path.exists(),
        "non-Claude driver must never write the Claude exploration subagent"
    );
}

#[test]
fn reused_workspace_cleans_up_stale_agent_file_without_touching_repo_agents() {
    let _shared = lock_shared_settings_dir();
    let _home = ClaudeConfigGuard::new();
    let dir = TempDir::new().unwrap();
    let input = WorkerSetupInput {
        workspace_path: dir.path().to_path_buf(),
        ..sample_input()
    };
    let agent_path = exploration_subagent_path(dir.path());
    let agents_dir = agent_path.parent().unwrap();

    // 1. Treated run creates `.claude/agents/boss-explorer.md`.
    write_workspace_files_with_options(&input, &ClaudeDriver, &treated()).unwrap();
    assert!(agent_path.exists());

    // 2. Subsequent control run removes it and the now-empty `.claude/agents/` dir.
    write_workspace_files(&input, &ClaudeDriver).unwrap();
    assert!(!agent_path.exists(), "control run must remove stale agent file");
    assert!(!agents_dir.exists(), "empty agents dir should be cleaned up");

    // 3. Re-run treated alongside a repo-owned agent file; reviewer reuse removes
    //    only the Boss-managed file and keeps the repo-owned agent intact.
    write_workspace_files_with_options(&input, &ClaudeDriver, &treated()).unwrap();
    let repo_agent = agents_dir.join("repo-custom.md");
    std::fs::write(&repo_agent, "---\nname: repo-custom\n---\n").unwrap();

    let mut reviewer = input.clone();
    reviewer.worker_kind = WorkerKind::Reviewer;
    write_workspace_files_with_options(&reviewer, &ClaudeDriver, &treated()).unwrap();
    assert!(!agent_path.exists(), "reviewer run must remove stale agent file");
    assert!(repo_agent.exists(), "repo-owned agent file must remain untouched");
}
