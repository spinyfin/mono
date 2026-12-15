//! Per-run Claude subagent definition for the `exploration_subagent`
//! experiment (token-consumption investigation R7 step 3).
//!
//! Kept in `boss_engine_driver::claude` so prompt composition (in
//! `boss_execution_runner`) and workspace materialisation (in `boss_engine`)
//! share one source of truth for the subagent name, filename, model, and
//! definition body.

/// Subdirectory under `<workspace>/.claude/` where Claude Code discovers
/// project-scoped custom subagents (loaded under both the default setting
/// sources and `claude_lean_environment_v2`'s `--setting-sources project,local`).
pub const EXPLORATION_SUBAGENT_AGENTS_SUBDIR: &str = "agents";

/// Name of the read-only exploration subagent. Namespaced with `boss-` so it
/// never collides with a repository's own `.claude/agents/*.md` definitions.
pub const EXPLORATION_SUBAGENT_NAME: &str = "boss-explorer";

/// Filename written under `<workspace>/.claude/agents/`.
pub const EXPLORATION_SUBAGENT_FILENAME: &str = "boss-explorer.md";

/// Cheap model alias assigned to the exploration subagent. Claude Code's
/// built-in `Explore` agent inherits the parent model; pinning `haiku` here
/// moves bulk file discovery off the main model, and restricting `tools` to
/// read-only tools avoids Haiku edit/bash permission prompts.
pub const EXPLORATION_SUBAGENT_MODEL: &str = "haiku";

/// Read-only tool allowlist for the exploration subagent.
pub const EXPLORATION_SUBAGENT_TOOLS: &str = "Read, Grep, Glob";

/// Render the Markdown agent definition written to
/// `<workspace>/.claude/agents/boss-explorer.md` for treated Claude Standard
/// launches.
pub fn render_exploration_subagent_definition() -> String {
    format!(
        "---\n\
         name: {EXPLORATION_SUBAGENT_NAME}\n\
         description: Fast read-only codebase locator for \"where does X live\" and file-discovery questions. Returns file paths, symbols, and short summaries without editing files.\n\
         tools: {EXPLORATION_SUBAGENT_TOOLS}\n\
         model: {EXPLORATION_SUBAGENT_MODEL}\n\
         ---\n\
         \n\
         You are a fast, read-only codebase locator. Answer \"where does X live\" and code-discovery questions concisely without editing files or running shell commands.\n\
         \n\
         - Use `Glob`, `Grep`, and targeted `Read` calls (with `offset` and `limit` on large files) to locate the exact files, types, functions, and call sites requested.\n\
         - Return a compact summary listing exact file paths, symbol names, approximate line ranges, and a one-line explanation of what each location does.\n\
         - Do not dump whole files, do not propose edits, and do not speculate beyond what you read.\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definition_has_valid_frontmatter_haiku_model_and_read_only_tools() {
        let def = render_exploration_subagent_definition();
        let after_open = def
            .strip_prefix("---\n")
            .expect("agent definition must start with YAML frontmatter");
        let (frontmatter, body) = after_open
            .split_once("\n---\n")
            .expect("agent definition must close YAML frontmatter");

        assert!(
            frontmatter
                .lines()
                .any(|l| l == format!("name: {EXPLORATION_SUBAGENT_NAME}"))
        );
        assert!(
            frontmatter
                .lines()
                .any(|l| l == format!("model: {EXPLORATION_SUBAGENT_MODEL}"))
        );
        assert!(
            frontmatter
                .lines()
                .any(|l| l == format!("tools: {EXPLORATION_SUBAGENT_TOOLS}"))
        );
        assert!(frontmatter.lines().any(|l| l.starts_with("description: ")));

        // Strictly read-only tools: never allow editing or running shell commands.
        let tools_line = frontmatter
            .lines()
            .find(|l| l.starts_with("tools: "))
            .expect("tools line present");
        for forbidden_tool in ["Edit", "Write", "Bash", "NotebookEdit"] {
            assert!(
                !tools_line.contains(forbidden_tool),
                "exploration subagent must not allow {forbidden_tool}: {tools_line}"
            );
        }

        assert!(body.contains("where does X live"), "{body}");
        assert!(body.contains("exact file paths"), "{body}");
        let lowered = def.to_lowercase();
        for hidden in ["experiment", "treatment", "control arm", "exploration_subagent", "a/b"] {
            assert!(!lowered.contains(hidden), "agent definition must not leak {hidden}");
        }
    }
}
