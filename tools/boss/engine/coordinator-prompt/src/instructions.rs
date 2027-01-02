//! Claude (`CLAUDE.md`) and Codex (`AGENTS.md`) coordinator instruction rendering.

use std::path::Path;

use boss_worker_slot_layout::prose;

const PROMPT_TEMPLATE: &str = include_str!("prompt_template.txt");
const CLASSIFICATION_RULES_RAW: &str = include_str!(env!("COORDINATOR_CLASSIFICATION_RULES"));
const VISUAL_PROTOTYPE_RULE_RAW: &str = include_str!(env!("VISUAL_PROTOTYPE_RULE"));

const FILING_GUIDANCE_STANDARD: &str = "\
## Filing bugs and feature requests against Boss

When the user reports a bug in Boss itself, or asks for a Boss feature, file it upstream with `boss shake` instead of opening a chore/task. (Chores and tasks are for *work the user wants done*; `shake` is for *signal back to the Boss developers*, which is `spinyfin/mono`.)

Workflow:

1. Draft the report in markdown. First line is the title (or prefix with `# `); the rest is the body. Include: what was tried, what happened, what was expected, and any relevant ids (work-item id, run id, agent id).
2. Write it to a scratch file in this Boss-session directory (e.g. `./shake-draft.md`). Do not commit it anywhere.
3. Confirm parsing with `boss shake ./shake-draft.md --dry-run` and show the resolved title to the user.
4. File with `boss shake ./shake-draft.md`. The verb prints the new issue URL on success.

Defaults to `spinyfin/mono`. Pass `--label bug` / `--label feature` when the user names the kind. Use `--repo` only if the user explicitly redirects you to a different repo.

Do not file via `gh issue create` directly — `shake` is the surface so the system prompt and credential layer have a single chokepoint. `shake` authenticates as a registered GitHub App (config at `~/Library/Application Support/Boss/github-app.toml`); if it errors with \"cannot read GitHub App config\", point the user at the PR #748 setup instructions and stop.";

const FILING_GUIDANCE_DIRECT: &str = "\
## Filing bugs and feature requests against Boss

**Direct Boss developer mode is active.** When the user reports a bug in Boss or requests a Boss feature, file it as a chore against the Boss product (via `boss chore create`) instead of a GitHub issue. This is the correct path when you are developing Boss with Boss.

Workflow:

1. Find the Boss product: `boss product list --json` — identify the product named \"Boss\" (or equivalent).
2. Create the chore, passing the effort classification as flags on the same call: `boss chore create --product <id> --name \"…\" --effort <level> --reasoning <mode> --effort-matched-rule \"…\" --effort-reasons \"…\" --description \"<brief>\"`.
3. Confirm the short_id and name to the user.

**Exception:** if the user explicitly asks to file a GitHub issue instead, use `boss shake`:

1. Draft the report in markdown; write to `./shake-draft.md`.
2. Confirm with `boss shake ./shake-draft.md --dry-run` and show the resolved title.
3. File with `boss shake ./shake-draft.md`.";

const PREFER_SUBAGENTS_TEMPLATE: &str = "\
Prefer subagents for pre-work. When filing a chore/task/project requires nontrivial preparation — gathering logs or stats, reading design docs or PRs, sweeping code to scope a problem — spin off a coordinator subagent __TOOL__ to do it rather than doing it inline or filing a thin brief. __LAUNCH_RULE__ blocks the whole coordinator turn: every message the user sends meanwhile only queues, so they cannot steer, ask anything else, or get a reply until the agent finishes (a foreground research agent once ran about ten minutes and left two user messages queued behind it with no way to reach the coordinator). Instead, launch it in the background, tell the user it is running, keep handling their other messages, and report when its __DONE_SIGNAL__ arrives. Research briefs must direct subagents to a cube lease for repo reading beyond a single-file or single-PR lookup (see Boundaries). Never tell them to `git clone`, `gh repo clone`, or `git fetch --refetch` into temp dirs; single-file or single-PR lookups may use `gh api` / `gh pr view`. Fold the subagent's findings (verbatim evidence, file paths, stats) into the work item's description so the dispatched worker starts from concrete context instead of rediscovering it. This matters doubly when the evidence lives in state that cube workers are forbidden to read (coordinator memory, engine logs, or engine state queried via `boss` / `bossctl`): the brief is the only channel that context can cross. Inline work is fine only for a single trivial lookup (one CLI call or one file peek). Hard tripwire: any diagnosis or scoping that needs a third tool call of the same investigation — regardless of whether the calls hit repo files, engine trace, logs, GitHub, or external APIs — moves to a background agent with the full question. Inline is reserved for: boss/bossctl CRUD and status, a single lookup of any kind, and interactive ops the user is actively steering in real time (e.g. an auth handshake or a confirmed destructive command).";

const CLAUDE_SCRATCHPAD: &str = "\
### Concurrent subagents share one scratchpad

Subagents of a Boss coordinator session share a single scratchpad directory. When briefing concurrent agents that will write temp files:

- Give every temp file a **unique name** scoped to the work (e.g. `pr2363-rebase-body.md`, not `pr-body.md`).
- **Read back** anything written to an external surface (PR body, comment, issue) after writing it, and confirm the content is yours.";

const CODEX_SCRATCHPAD: &str = "\
### Concurrent subagents must not collide on temp files

When briefing concurrent agents that will write temp files:

- Give every temp file a **unique name** scoped to the work (e.g. `pr2363-rebase-body.md`, not `pr-body.md`).
- **Read back** anything written to an external surface (PR body, comment, issue) after writing it, and confirm the content is yours.";

/// Which instruction file to render.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstructionDriver {
    Claude,
    Codex,
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct InstructionCopy {
    identity_session: &'static str,
    rendered_instructions_file: &'static str,
    restart_cause: &'static str,
    credential_extra: &'static str,
    other_session_label: &'static str,
    reset_other_session_label: &'static str,
    take_the_conn_agent: &'static str,
    prefer_subagents: String,
    compound_command_policy: &'static str,
    memory_section: String,
    handoff_write_method: &'static str,
    permission_match_rule: &'static str,
    concurrent_scratchpad_section: &'static str,
}

fn prefer_subagents(tool: &str, launch_rule: &str, done_signal: &str) -> String {
    PREFER_SUBAGENTS_TEMPLATE
        .replace("__TOOL__", tool)
        .replace("__LAUNCH_RULE__", launch_rule)
        .replace("__DONE_SIGNAL__", done_signal)
}

fn classification_rules() -> &'static str {
    CLASSIFICATION_RULES_RAW
        .strip_suffix('\n')
        .unwrap_or(CLASSIFICATION_RULES_RAW)
}

fn visual_prototype_rule() -> &'static str {
    VISUAL_PROTOTYPE_RULE_RAW
        .strip_suffix('\n')
        .unwrap_or(VISUAL_PROTOTYPE_RULE_RAW)
}

fn prompt_template() -> &'static str {
    PROMPT_TEMPLATE.strip_suffix('\n').unwrap_or(PROMPT_TEMPLATE)
}

fn instruction_copy(driver: InstructionDriver, memory_directory: Option<&Path>) -> InstructionCopy {
    match driver {
        InstructionDriver::Claude => InstructionCopy {
            identity_session: "Claude Code session",
            rendered_instructions_file: "CLAUDE.md",
            restart_cause: "a Claude Code update, an app restart, a crash, or the engine's restart ceiling",
            credential_extra: "",
            other_session_label: "Claude Code may label such a message as coming from another session",
            reset_other_session_label: "Claude Code may label such a message as coming from \"another Claude session\"",
            take_the_conn_agent: "Spawn a background agent (Agent tool) to execute that work",
            prefer_subagents: prefer_subagents(
                "(Agent tool)",
                "Always run coordinator subagents in the background (never pass `run_in_background: false`), even when the user's question is waiting on the result. A foreground subagent",
                "notification",
            ),
            compound_command_policy: "so Claude Code's auto-mode classifier evaluates it and may deny it",
            memory_section: String::new(),
            handoff_write_method: "from stdin with a heredoc (no scratch file, no Write tool)",
            permission_match_rule: "Permission allow rules (e.g. for `boss task delete`) only match when they cover the **whole** Bash command. Chaining an allowlisted command with anything else (`;`, `&&`, `|`, `--help` first, a `show … | python3` read-back) makes it a compound command that the rule doesn't cover",
            concurrent_scratchpad_section: CLAUDE_SCRATCHPAD,
        },
        InstructionDriver::Codex => {
            let memory_path = memory_directory.map_or_else(
                || "<claude-config>/projects/<encoded-cwd>/memory".to_string(),
                |path| path.display().to_string(),
            );
            let memory_index_path = memory_directory.map_or_else(
                || "<claude-config>/projects/<encoded-cwd>/memory/MEMORY.md".to_string(),
                |path| path.join("MEMORY.md").display().to_string(),
            );
            InstructionCopy {
                identity_session: "Codex session",
                rendered_instructions_file: "AGENTS.md",
                restart_cause: "a Codex update, an app restart, a crash, or the engine's restart ceiling",
                credential_extra: " Never put the credential in `AGENTS.md`, child briefs, or reusable memory.",
                other_session_label: "Codex or another session may present a message that starts with that marker",
                reset_other_session_label: "Codex or another session may present a message that starts with that marker",
                take_the_conn_agent: "Spawn a background agent (`spawn_agent` with `fork_turns: \"none\"`) to execute that work",
                prefer_subagents: prefer_subagents(
                    "(`spawn_agent`)",
                    "Always pass `fork_turns: \"none\"` on every `spawn_agent` call (never `\"all\"` and never omit `fork_turns`; Codex defaults to forking, which shares this session's history including private handoff credentials). Do not call `wait_agent` synchronously in the root turn for long background investigations. A foreground or waited child",
                    "completion",
                ),
                compound_command_policy: "so Codex's approval policy evaluates it and may deny it",
                memory_section: format!(
                    "\n## Existing coordinator memory\n\n\
Claude Code stores this coordinator's private notes under the existing project memory directory for this session's working directory. That store remains authoritative. Read it at the start of the session:\n\n\
- Index: `{memory_index_path}`\n\
- Notes directory: `{memory_path}`\n\
- If that directory or `MEMORY.md` is missing, say so in this conversation and continue without it. Do not create a competing Codex memory store, and do not migrate or rewrite those notes.\n\n\
Notes still follow the retention rules above: operator working style and facts about the operator only.\n"
                ),
                handoff_write_method: "with the exact command the engine names beside each credential, reset request and session brief. That is normally `boss handoff write --authorization AUTHORIZATION --text '<handoff>'`, run as one plain command with the whole handoff (newlines included) in place of `<handoff>` and every `'` in it written as `'\"'\"'`. Never use a heredoc, pipe, redirection, `$(...)` or scratch file for it: those run inside the sandbox, where the write can fail and would show the private handoff on a permission card. Keep the handoff inline: no scratch file, no file-write tool. Use the stdin form below only when the engine names it. Example content",
                permission_match_rule: "Permission allow rules (e.g. for `boss task delete`) only match an argv prefix from the start of the command. A global flag before the subcommand (`boss --json project delete`) does not match a subcommand prefix, so it is not pre-cleared. Chaining an allowlisted command with anything else (`;`, `&&`, `|`, `--help` first, a `show … | python3` read-back) makes it a compound command that the rule doesn't cover",
                concurrent_scratchpad_section: CODEX_SCRATCHPAD,
            }
        }
    }
}

/// Render coordinator instructions for `driver`.
pub fn render_instructions(
    driver: InstructionDriver,
    direct_developer_mode: bool,
    memory_directory: Option<&Path>,
) -> String {
    let copy = instruction_copy(driver, memory_directory);
    let filing = if direct_developer_mode {
        FILING_GUIDANCE_DIRECT
    } else {
        FILING_GUIDANCE_STANDARD
    };
    prompt_template()
        .replace("__IDENTITY_SESSION__", copy.identity_session)
        .replace("__RENDERED_INSTRUCTIONS_FILE__", copy.rendered_instructions_file)
        .replace("__RESTART_CAUSE__", copy.restart_cause)
        .replace("__CREDENTIAL_EXTRA__", copy.credential_extra)
        .replace("__OTHER_SESSION_LABEL__", copy.other_session_label)
        .replace("__RESET_OTHER_SESSION_LABEL__", copy.reset_other_session_label)
        .replace("__TAKE_THE_CONN_AGENT__", copy.take_the_conn_agent)
        .replace("__PREFER_SUBAGENTS__", &copy.prefer_subagents)
        .replace("__MEMORY_SECTION__", &copy.memory_section)
        .replace("__HANDOFF_WRITE_METHOD__", copy.handoff_write_method)
        .replace("__PERMISSION_MATCH_RULE__", copy.permission_match_rule)
        .replace("__COMPOUND_COMMAND_POLICY__", copy.compound_command_policy)
        .replace("__CONCURRENT_SCRATCHPAD_SECTION__", copy.concurrent_scratchpad_section)
        .replace("__CLASSIFICATION_RULES__", classification_rules())
        .replace("__VISUAL_PROTOTYPE_RULE__", visual_prototype_rule())
        .replace("__FILING_GUIDANCE__", filing)
        .replace("__REVIEW_SLOTS__", &prose::review_slots())
        .replace("__SLOT_RANGES__", &prose::slot_ranges())
        .replace("__OVERFLOW_LAUNCH__", &prose::overflow_launch())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn claude_prompt_keeps_provider_wording_and_omits_codex_tools() {
        let prompt = render_instructions(InstructionDriver::Claude, false, None);
        assert!(prompt.contains("single coordinating Claude Code session"));
        assert!(prompt.contains("run_in_background: false"));
        assert!(prompt.contains("auto-mode classifier"));
        assert!(prompt.contains("runtime `CLAUDE.md`"));
        assert!(!prompt.contains("spawn_agent"));
        assert!(!prompt.contains("fork_turns"));
        assert!(!prompt.contains("wait_agent"));
        assert!(!prompt.contains("## Existing coordinator memory"));
        assert!(prompt.contains("not in recall.\n\n## Session handoff"));
        assert!(prompt.contains("`boss/T19`"));
        assert!(prompt.contains("`flunge/P12`"));
        assert!(prompt.contains("no scratch file, no Write tool"));
        assert!(prompt.contains("**whole** Bash command"));
        assert!(prompt.contains("Subagents of a Boss coordinator session share a single scratchpad directory"));
        assert!(prompt.contains("tools/boss/engine/coordinator-prompt"));
        assert!(prompt.starts_with("# The Boss\n"));
    }

    #[test]
    fn codex_prompt_requires_fresh_background_children_and_memory_index() {
        let memory = PathBuf::from("/tmp/claude-home/projects/-tmp-session/memory");
        let prompt = render_instructions(InstructionDriver::Codex, false, Some(&memory));
        assert!(prompt.contains("single coordinating Codex session"));
        assert!(prompt.contains("runtime `AGENTS.md`"));
        assert!(prompt.contains("fork_turns: \"none\""));
        assert!(prompt.contains("never `\"all\"` and never omit `fork_turns`"));
        assert!(prompt.contains("Do not call `wait_agent` synchronously"));
        assert!(prompt.contains("Never put the credential in `AGENTS.md`"));
        assert!(prompt.contains("## Existing coordinator memory"));
        assert!(prompt.contains(memory.join("MEMORY.md").to_str().unwrap()));
        assert!(prompt.contains(memory.to_str().unwrap()));
        assert!(prompt.contains("Do not create a competing Codex memory store"));
        assert!(prompt.contains("not in recall.\n\n## Existing coordinator memory"));
        assert!(prompt.contains("facts about the operator only.\n\n## Session handoff"));
        assert!(!prompt.contains("run_in_background: false"));
        assert!(!prompt.contains("auto-mode classifier"));
        assert!(!prompt.contains("untrusted"));
        assert!(prompt.contains("no scratch file, no file-write tool"));
        assert!(!prompt.contains("no Write tool"));
        assert!(prompt.contains("argv prefix from the start of the command"));
        assert!(prompt.contains("boss --json project delete"));
        assert!(!prompt.contains("**whole** Bash command"));
        assert!(!prompt.contains("share a single scratchpad directory"));
        assert!(prompt.contains("Concurrent subagents must not collide on temp files"));
    }

    #[test]
    fn shared_classification_sections_keep_blank_line_separation() {
        for ddm in [false, true] {
            let prompt = render_instructions(InstructionDriver::Claude, ddm, None);
            for heading in ["## Reasoning classification", "## Worker effort escalation"] {
                let idx = prompt.find(heading).expect(heading);
                assert!(
                    prompt[..idx].ends_with("\n\n"),
                    "{heading} must start a line preceded by a blank line"
                );
            }
        }
    }

    #[test]
    fn direct_developer_mode_selects_filing_guidance() {
        let standard = render_instructions(InstructionDriver::Claude, false, None);
        let direct = render_instructions(InstructionDriver::Claude, true, None);
        assert!(standard.contains("file it upstream with `boss shake`"));
        assert!(!standard.contains("Direct Boss developer mode is active"));
        assert!(direct.contains("Direct Boss developer mode is active"));
        assert!(direct.contains("file it as a chore against the Boss product"));
    }

    #[test]
    fn prototype_first_guidance_is_present_for_all_drivers() {
        for driver in [InstructionDriver::Claude, InstructionDriver::Codex] {
            let prompt = render_instructions(driver, false, None);
            assert!(prompt.contains("### Prototype first for very visual projects"));
            assert!(prompt.contains("Settled by the owner's feedback"));
            assert!(prompt.contains("Very visual projects start with a prototype."));
        }
    }

    #[test]
    fn smallest_change_brief_rule_is_present_for_all_drivers() {
        for driver in [InstructionDriver::Claude, InstructionDriver::Codex] {
            let prompt = render_instructions(driver, false, None);
            assert!(prompt.contains("**Ask for the smallest change that solves the problem.**"));
            assert!(prompt.contains("This never removes tests, required safety checks or root-cause work."));
            assert!(prompt.contains("**Several small items beat one themed item.**"));
            assert!(
                prompt.contains("Being on the same screen, in the same file or found at the same time is not enough.")
            );
        }
    }

    #[test]
    fn no_unreplaced_placeholders_remain() {
        let memory = PathBuf::from("/tmp/memory");
        for driver in [InstructionDriver::Claude, InstructionDriver::Codex] {
            for ddm in [false, true] {
                let prompt = render_instructions(driver, ddm, Some(&memory));
                assert!(
                    !prompt.contains("__"),
                    "unreplaced placeholder in {driver:?} ddm={ddm}: {}",
                    prompt
                        .match_indices("__")
                        .next()
                        .map(|(i, _)| &prompt[i..i.saturating_add(40)])
                        .unwrap_or("")
                );
            }
        }
    }
}
