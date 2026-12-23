// Generated from tools/boss/engine/core/src/coordinator_tmux/coordinator_permissions.json.
// Do not edit by hand; update the JSON and regenerate.
enum CoordinatorPermissionsPolicy {
    static let codexProjectDocMaxBytes: Int = 262144

    static let claudeBaselinePermissionsAllow: [String] = [
        "Bash(boss *)",
        "Bash(bossctl *)",
        "Bash(gh pr view *)",
        "Bash(gh pr list *)",
        "Bash(gh pr checks *)",
        "Bash(gh pr comments *)",
        "Bash(gh pr close *)",
        "Bash(gh pr comment *)",
        "Bash(gh pr ready *)",
        "Bash(gh pr edit *)",
        "Bash(gh issue view *)",
        "Bash(gh issue list *)",
        "Bash(jj log *)",
        "Bash(jj status)",
        "Bash(jj diff *)",
        "Read",
        "Glob",
        "Grep",
        "TodoWrite",
    ]

    static let claudeAutoModeAllow: [String] = [
        "Bash(boss task delete *)",
        "Bash(boss task restore *)",
        "Bash(boss task update *)",
        "Bash(boss chore update *)",
        "Bash(boss handoff write *)",
        "Bash(boss handoff show)",
        "Bash(boss handoff show *)",
        "Bash(boss handoff verify *)",
        "Bash(gh pr close *)",
        "Bash(gh pr comment *)",
        "Bash(gh pr ready *)",
        "Bash(gh pr edit *)",
    ]
}
