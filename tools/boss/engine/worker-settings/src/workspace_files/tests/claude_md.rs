use super::super::*;
use super::helpers::*;

fn assert_instruction_files_not_reread(rendered: &str) {
    assert!(
        rendered.contains("already included in your prompt") && rendered.contains("Do NOT re-read them"),
        "rules file must say the instruction files are already loaded; got:\n{rendered}",
    );
    assert!(
        rendered.contains("read the new version from the diff"),
        "rules file must cover a change that edits an instruction file; got:\n{rendered}",
    );
    assert!(
        !rendered.contains("Follow the repo's instruction files at the reviewed head"),
        "rules file must not send the worker off to read the instruction files; got:\n{rendered}",
    );
}

#[test]
fn standard_worker_rules_say_instruction_files_are_already_loaded() {
    assert_instruction_files_not_reread(&claude_md_for(&sample_input()));
}

#[test]
fn claude_md_mentions_workspace_and_lease() {
    let input = sample_input();
    let rendered = claude_md_for(&input);
    assert!(rendered.contains(input.workspace_path.to_str().unwrap()));
    assert!(rendered.contains(&input.lease_id));
    assert!(rendered.contains("`jj`"));
    assert!(rendered.contains("PR"));
}

#[test]
fn claude_md_explains_origin_is_the_real_github_upstream() {
    // Workers must be told that in a (shared-store) cube workspace `origin`
    // IS the real GitHub upstream, that `jj git push` reaches GitHub, and
    // that a push can be confirmed against GitHub's head sha.
    let input = sample_input();
    let rendered = claude_md_for(&input);
    assert!(rendered.contains("real GitHub upstream"));
    assert!(rendered.contains("SHARES one"));
    assert!(rendered.contains(".head.sha") || rendered.contains(".commit.sha"));
}

#[test]
fn claude_md_forbids_editor_fallthrough_for_commit_messages() {
    let input = sample_input();
    let rendered = claude_md_for(&input);
    // The rule must explicitly call out `-m` and the editor
    // fallthrough so a worker that grepped only for "commit" still
    // hits the guidance.
    assert!(rendered.contains("-m"));
    assert!(rendered.contains("$EDITOR"));
    assert!(rendered.contains("jj describe"));
    assert!(rendered.contains("git commit"));
}

#[test]
fn review_guide_kind_renders_read_only_claude_md_without_pr_mandate() {
    let mut input = sample_input();
    input.worker_kind = WorkerKind::ReviewGuide;
    let rendered = claude_md_for(&input);
    assert!(
        rendered.contains("review-guide"),
        "review-guide CLAUDE.md must name the kind; got:\n{rendered}",
    );
    assert!(
        rendered.contains("propose review-guide"),
        "review-guide CLAUDE.md must teach the submit verb; got:\n{rendered}",
    );
    assert!(
        !rendered.contains("Pull requests are the deliverable"),
        "review-guide CLAUDE.md must not include the standard PR-required reminder",
    );
    assert!(
        !rendered.contains("A task is not complete until a PR exists"),
        "review-guide CLAUDE.md must not teach PR creation",
    );
    assert!(rendered.contains(&input.lease_id));
    assert!(rendered.contains(input.workspace_path.to_str().unwrap()));
    assert!(
        rendered.contains("`rg`"),
        "review-guide CLAUDE.md must name the allowed search command; got:\n{rendered}",
    );
    assert!(
        !rendered.contains("`grep`"),
        "review-guide CLAUDE.md must not advertise grep, which the command guard denies; got:\n{rendered}",
    );
    assert_instruction_files_not_reread(&rendered);
    assert!(
        rendered.contains("Screenshot evidence lives in Boss attachments"),
        "review-guide CLAUDE.md must name attach-only screenshot evidence; got:\n{rendered}",
    );
    for command in ["`cat`", "`nl`", "`head`", "`tail`", "`wc -l`", "`sed -n`"] {
        assert!(
            rendered.contains(command),
            "review-guide CLAUDE.md must list allowed shell command {command}; got:\n{rendered}",
        );
    }
}

#[test]
fn triage_kind_renders_triage_claude_md_without_pr_mandate() {
    let mut input = sample_input();
    input.worker_kind = WorkerKind::Triage;
    let rendered = claude_md_for(&input);
    // Routed to the triage CLAUDE.md: restates the marker contract.
    assert!(
        rendered.contains("automation: task") && rendered.contains("automation: skip"),
        "triage worker CLAUDE.md must restate the decision-marker contract",
    );
    // Must NOT carry the Standard implementation PR-delivery mandate — that
    // conflict is what leaves triage runs ending without a decision marker.
    assert!(
        !rendered.contains("Pull requests are the deliverable"),
        "triage CLAUDE.md must not include the standard PR-required reminder",
    );
    assert!(
        !rendered.contains("PR creation is your terminal act"),
        "triage CLAUDE.md must not state PR creation is the terminal act",
    );
    // Lease id surfaced, workspace path not hardcoded.
    assert!(rendered.contains(&input.lease_id));
    assert!(
        !rendered.contains(input.workspace_path.to_str().unwrap()),
        "triage CLAUDE.md must not hardcode the workspace path",
    );
}

#[test]
fn claude_md_warns_against_touching_boss_state_dir() {
    // A worker that misses the harness-level deny rule (e.g. a
    // future claude-code release changes the rule format) needs
    // a soft soft-rule in the CLAUDE.md system prompt to know
    // it's off-limits. Belt-and-suspenders.
    let input = sample_input();
    let rendered = claude_md_for(&input);
    assert!(
        rendered.contains("Library/Application Support/Boss"),
        "CLAUDE.md must call out the Boss state dir explicitly",
    );
    assert!(
        rendered.contains("bossctl"),
        "CLAUDE.md must explicitly identify bossctl as coordinator-only",
    );
}

/// Workers must be told jj is the VCS, not git. A worker that reaches for raw
/// `git` in a cube workspace hits a bare-repo surprise (there is no `.git/` at
/// the workspace root), so the jj-first mandate is load-bearing rather than
/// stylistic.
#[test]
fn claude_md_mandates_jj_first_vcs() {
    let input = sample_input();
    let rendered = claude_md_for(&input);
    assert!(
        rendered.contains("Use `jj` for all VCS"),
        "CLAUDE.md must state the jj-first mandate; got:\n{rendered}",
    );
    assert!(
        rendered.contains("Do not invoke `git` directly"),
        "CLAUDE.md must steer workers off raw git; got:\n{rendered}",
    );
}

/// The sibling-workspace boundary is a containment property, not prose polish:
/// every worker shares a workspaces root (cube decides where — its layout is
/// an implementation detail the prompt must not hardcode) with other live
/// workers, and an edit that strays outside this workspace corrupts someone
/// else's in-flight task. The deny rules fence this at the permission layer;
/// this assertion pins the matching instruction the worker actually reads.
#[test]
fn claude_md_forbids_touching_sibling_workspaces() {
    let input = sample_input();
    let rendered = claude_md_for(&input);
    assert!(
        rendered.contains("Do not modify files outside this workspace"),
        "CLAUDE.md must fence workers into their own workspace; got:\n{rendered}",
    );
    assert!(
        rendered.contains("Sibling workspaces"),
        "CLAUDE.md must call out sibling workspaces as off-limits; got:\n{rendered}",
    );
}

#[test]
fn claude_md_warns_against_force_tracking_dot_claude() {
    let input = sample_input();
    let rendered = claude_md_for(&input);
    // The CLAUDE.md must remind workers not to override the
    // engine's gitignore — otherwise a worker that runs into a
    // status surprise might `jj file track` the engine plumbing
    // back into its PR, undoing the fix.
    assert!(rendered.contains(".claude/"));
    assert!(rendered.contains("force") || rendered.contains("track"));
}

/// Authoring-side guardrail against reimplementing existing infrastructure.
/// A prior incident saw a sixth hand-rolled Anthropic Messages API client
/// land unflagged. Standard workers must be told to search for an existing
/// implementation before building a cross-cutting capability, and that a
/// genuinely-necessary duplication needs an explicit justification recorded
/// in the PR description.
#[test]
fn claude_md_has_reuse_before_you_build_guardrail() {
    let input = sample_input();
    let rendered = claude_md_for(&input);
    assert!(
        rendered.contains("Reuse before you build"),
        "expected a 'Reuse before you build' section"
    );
    assert!(
        rendered.contains("search the repo for an existing"),
        "expected guidance to search the repo before implementing cross-cutting capabilities"
    );
    assert!(
        rendered.contains("API/HTTP client"),
        "expected the guardrail to name API/HTTP clients as an example cross-cutting capability"
    );
    assert!(
        rendered.contains("say so explicitly") && rendered.contains("PR description with the reason"),
        "expected the justified-exception escape hatch to require an explicit PR description note"
    );
}

/// Reviewer and triage workers never author new code, so the authoring-side
/// reuse guardrail (which references "PR description" justification for
/// implementers) must be scoped to standard workers only.
#[test]
fn reviewer_claude_md_omits_reuse_before_you_build_guardrail() {
    let rendered = crate::pr_review::render_reviewer_claude_md(
        "lease-1",
        "/tmp/ws",
        crate::prompt_fragments::absolute_paths_fragment(),
        crate::prompt_fragments::boundaries_and_probes_fragment(),
    );
    assert!(
        !rendered.contains("Reuse before you build"),
        "reviewer CLAUDE.md must not include the authoring-side guardrail"
    );
}

#[test]
fn claude_md_pr_section_is_front_and_centre() {
    // The PR rule moved out from after Boundaries and now sits
    // immediately after the intro. If a future edit buries it
    // again, this test will fail and the writer can move it back.
    let input = sample_input();
    let rendered = claude_md_for(&input);
    let pr_offset = rendered
        .find("Pull requests are the deliverable")
        .expect("expected the strengthened PR heading to be present");
    let workspace_offset = rendered
        .find("## Your workspace")
        .expect("expected the workspace heading to be present");
    assert!(
        pr_offset < workspace_offset,
        "PR section must come before `## Your workspace`",
    );
    // Resuming-work guidance must mention how to detect an
    // existing PR rather than just letting the worker open a duplicate —
    // via `boss pr status` (Boss already tracks the PR, and resolves it
    // correctly even for revision tasks where `task.pr_url` is NULL), not
    // a `gh` hunt.
    assert!(
        rendered.contains("check first with `\"$BOSS_BIN\" pr status`"),
        "resuming-work guidance must name $BOSS_BIN pr status, got a snippet around PR section"
    );
    assert!(
        !rendered.contains("gh pr list --head"),
        "worker CLAUDE.md must not send workers to GitHub to find their own PR"
    );
    assert!(rendered.contains("not complete until a PR exists"));
    assert!(rendered.contains("make the done declaration your last tool call"));
    // Empty-diff guard: the worker must verify the diff is non-empty
    // before pushing so the engine's empty-diff probe is never needed.
    assert!(
        rendered.contains("jj diff -r @"),
        "CLAUDE.md must remind workers to verify the diff before pushing",
    );
}

#[test]
fn claude_md_requires_concrete_pr_evidence_or_specific_limitations() {
    let rendered = claude_md_for(&sample_input());
    for rule in [
        "Every PR body must contain an evidence section.",
        "Never write CI\nstatus, a Buildkite link,",
        "commands run and their results",
        "repeated-run counts for flake fixes",
        "measurements, before/after behavior",
        "screenshots registered via `\"$BOSS_BIN\" attach`",
        "A bare \"tests pass\" is not enough",
        "state the specific limitation and what would be",
        "needed to gather it",
        "like-for-like before/after measurement",
        "name what will measure it after merge",
        "Summarize registered screenshots by caption in the evidence",
        "Do not put an attachment URL",
        "uploads.github.com/user-attachments",
    ] {
        assert!(rendered.contains(rule), "missing evidence rule: {rule}");
    }
    assert!(!rendered.contains("describe\nthe screenshot in prose"));
}

#[test]
fn claude_md_has_cube_pr_create_section() {
    let input = sample_input();
    let rendered = claude_md_for(&input);
    assert!(
        rendered.contains("Creating a PR from a jj workspace"),
        "expected a 'Creating a PR from a jj workspace' section",
    );
    assert!(
        rendered.contains("`\"$CUBE_BIN\" pr create --branch <name>` — new PR"),
        "expected $CUBE_BIN pr create to be the canonical PR creation command",
    );
    assert!(
        rendered.contains("`\"$CUBE_BIN\" pr update --branch <name>` — existing PR"),
        "expected $CUBE_BIN pr update to be the canonical PR-advancing command",
    );
    assert!(
        !rendered.contains("cube pr ensure"),
        "new CLAUDE.md guidance must not mention the deprecated cube pr ensure",
    );
    assert!(rendered.contains("--branch"), "expected --branch flag guidance",);
    assert!(
        rendered.contains("jj bookmark set"),
        "expected canonical bookmark advancement command",
    );
}

#[test]
fn claude_md_documents_pr_status_and_body_verbs() {
    let input = sample_input();
    let rendered = claude_md_for(&input);
    assert!(
        rendered.contains("\"$BOSS_BIN\" pr status --json"),
        "expected `$BOSS_BIN` pr status to be introduced with a concrete invocation",
    );
    assert!(
        rendered.contains("\"$BOSS_BIN\" pr status --refresh --json"),
        "expected the --refresh flag to be documented as a concrete invocation",
    );
    assert!(
        rendered.contains("`\"$BOSS_BIN\" pr body`"),
        "expected `$BOSS_BIN` pr body to be introduced",
    );
    assert!(
        rendered.contains("NULL for a revision task by design"),
        "expected `$BOSS_BIN` pr status to be pointed at as the cheapest PR-discovery check, and \
         `boss context`'s `task.pr_url` field to be called out as unreliable for revision \
         workers (it is NULL by design — the chain root owns the PR, not the revision)",
    );
    // Semantics must be stated, not just the verb name: staleness and the
    // null-body case, per the design's requirement that a worker not
    // distrust or misuse the verb right after pushing.
    assert!(
        rendered.contains("not live GitHub truth"),
        "expected the CLAUDE.md to state that boss pr status reflects a stored observation, not live state",
    );
    assert!(
        rendered.contains("refresh_throttled"),
        "expected the bounded-refresh throttling behavior to be documented",
    );
    assert!(
        rendered.contains("does NOT mean the PR has an empty") || rendered.contains("brand-new PR flow"),
        "expected the null-body case (no snapshot yet) to be explained, not left for the worker to guess",
    );
}

#[test]
fn claude_md_explains_no_git_at_workspace_root() {
    // Workers must know why bare `gh` calls fail before reaching for the fix.
    let input = sample_input();
    let rendered = claude_md_for(&input);
    assert!(
        rendered.contains("fatal: not a git repository") || rendered.contains("no `.git/`"),
        "expected an explanation of why bare gh fails in a jj workspace",
    );
}

#[test]
fn claude_md_draft_directive_present_when_enabled() {
    let mut input = sample_input();
    input.draft_pr_mode = true;
    let rendered = claude_md_for(&input);
    assert!(
        rendered.contains("--draft"),
        "CLAUDE.md must include --draft directive when draft_pr_mode is true",
    );
    assert!(
        rendered.contains("Default PR creation mode: pass `--draft` to `\"$CUBE_BIN\" pr create`"),
        "draft directive must reference $CUBE_BIN pr create",
    );
}

#[test]
fn claude_md_draft_directive_absent_when_disabled() {
    let input = sample_input(); // draft_pr_mode: false
    let rendered = claude_md_for(&input);
    assert!(
        !rendered.contains("--draft"),
        "CLAUDE.md must NOT include --draft directive when draft_pr_mode is false",
    );
    assert!(
        rendered.contains("It is marked ready\nfor review automatically"),
        "a run must be told not to publish its own draft",
    );
}

#[test]
fn reviewer_claude_md_states_read_only_mandate() {
    let mut input = sample_input();
    input.worker_kind = WorkerKind::Reviewer;
    let rendered = claude_md_for(&input);
    // Must contain the read-only mandate section.
    assert!(
        rendered.contains("Read-only mandate"),
        "reviewer CLAUDE.md must contain read-only mandate section",
    );
    // Must contain both lease id and workspace path — reviewers need both to
    // navigate the workspace that the engine checked out to the PR head.
    assert!(rendered.contains(&input.lease_id));
    assert!(
        rendered.contains(input.workspace_path.to_str().unwrap()),
        "reviewer CLAUDE.md must include workspace path (workspace is checked out to PR head)",
    );
    // Must mention that the workspace is at the PR head.
    assert!(
        rendered.contains("checked out to the PR head"),
        "reviewer CLAUDE.md must mention that the workspace is at the PR head",
    );
    // Must NOT contain the standard PR-required delivery mandate from
    // the implementation worker CLAUDE.md.
    assert!(
        !rendered.contains("Pull requests are the deliverable"),
        "reviewer CLAUDE.md must not include the standard PR-required reminder",
    );
    // Must not instruct the reviewer to create a PR — the tool is listed
    // only as a *forbidden* action, not as a delivery requirement.
    assert!(
        !rendered.contains("A task is not complete until a PR exists"),
        "reviewer CLAUDE.md must not include the implementation PR mandate",
    );
}

#[test]
fn reviewer_claude_md_mentions_allowed_read_only_tools() {
    let mut input = sample_input();
    input.worker_kind = WorkerKind::Reviewer;
    let rendered = claude_md_for(&input);
    assert!(rendered.contains("gh pr diff"), "must mention gh pr diff");
    assert!(rendered.contains("gh pr view"), "must mention gh pr view");
    assert!(rendered.contains("jj log"), "must mention jj log");
}

#[test]
fn standard_claude_md_is_unchanged_by_reviewer_branch() {
    // Verify the reviewer kind change does not affect standard workers.
    let input = sample_input(); // WorkerKind::Standard
    let rendered = claude_md_for(&input);
    assert!(rendered.contains("Pull requests are the deliverable"));
    assert!(rendered.contains("`\"$CUBE_BIN\" pr create --branch <name>` — new PR"));
    assert!(rendered.contains("real GitHub upstream"));
}

/// Every worker prompt renderer must carry the absolute-paths instruction.
///
/// The harness behaviour it steers around (a compound `cd` + relative file
/// read is not auto-approved, and for `grep`/`rg`/`diff`/`git`/`cp`/`mv` is
/// refused outright) is not worker-kind-specific, so a renderer that misses
/// it leaves that worker kind able to stall on a permission dialog with no
/// human watching. Rendered through `render_claude_md` for each kind so a new
/// kind that forgets the fragment fails here.
#[test]
fn every_worker_kind_claude_md_carries_the_absolute_paths_instruction() {
    let heading = "## Always use absolute paths";
    for kind in WorkerKind::ALL {
        let label = format!("{kind:?}");
        let mut input = sample_input();
        input.worker_kind = kind.clone();
        let rendered = claude_md_for(&input);
        assert!(
            rendered.contains(heading),
            "{label} CLAUDE.md must carry the {heading:?} section",
        );
        match kind {
            // The review-guide command guard denies `grep`, so this kind cannot
            // embed the shared fragment (which names grep). It still teaches
            // never-`cd` / absolute paths using only allowed read-only tools.
            WorkerKind::ReviewGuide => {
                assert!(!rendered.contains("git -C"));
                assert!(
                    rendered.contains("never `cd`"),
                    "{label} CLAUDE.md must still forbid `cd`: {rendered}",
                );
                assert!(
                    !rendered.contains("`grep`"),
                    "{label} CLAUDE.md must not advertise grep, which the command guard denies",
                );
            }
            WorkerKind::Standard
            | WorkerKind::Reviewer
            | WorkerKind::Triage
            | WorkerKind::AnswerAgent
            | WorkerKind::Progression => {
                assert!(
                    rendered.contains(crate::prompt_fragments::absolute_paths_fragment()),
                    "{label} CLAUDE.md must embed the shared fragment verbatim, not a paraphrase",
                );
            }
        }
    }
}

#[test]
fn claude_md_routes_revision_blocking_prs_to_prerequisite_and_later_work_to_followup() {
    let mut input = sample_input();
    assert!(!claude_md_for(&input).contains("## Revisions"));
    input.execution_kind = "revision_implementation".into();
    let rendered = claude_md_for(&input);
    assert!(
        rendered.contains("## Revisions"),
        "worker rules must carry a Revisions section; got:\n{rendered}",
    );
    assert!(
        rendered.contains("A revision never opens a new PR"),
        "worker rules must state a revision never opens a new PR; got:\n{rendered}",
    );
    assert!(
        rendered
            .contains("propose done --outcome blocked --summary \"<blocker>\" --answer-type create-prerequisite-task")
            && rendered.contains("--prerequisite-name")
            && rendered.contains("--prerequisite-brief"),
        "worker rules must route a PR that must land first to create-prerequisite-task; got:\n{rendered}",
    );
    assert!(
        rendered.contains("propose followup-task")
            && rendered.contains("only for non-blocking work that can happen later"),
        "worker rules must keep followup-task as the non-blocking path; got:\n{rendered}",
    );
    assert!(
        rendered.contains("end the run with `\"$BOSS_BIN\" propose done --outcome blocked --summary \"<blocker>\"`"),
        "worker rules: must steer a blocked guard/policy/decision to the CLI; got:\n{rendered}",
    );
    assert!(
        !rendered.contains("[blocked]"),
        "worker rules: must not teach the legacy marker; got:\n{rendered}",
    );
}

#[test]
fn claude_md_steers_blocked_progress_to_done_declaration() {
    let input = sample_input();
    let rendered = claude_md_for(&input);
    assert!(
        rendered.contains("propose done --outcome blocked"),
        "worker rules must steer a blocked guard/policy/decision to the done declaration; got:\n{rendered}",
    );
    assert!(
        !rendered.contains("[blocked] reason=\"<specific question>\""),
        "worker rules must not teach the retired blocked marker; got:\n{rendered}",
    );
}

#[test]
fn slim_worker_rules_keep_done_declaration_and_question_guidance_when_protocol_is_legacy() {
    let mut input = sample_input();
    assert_eq!(input.worker_terminal_protocol, WorkerTerminalProtocol::Legacy);

    input.execution_kind = "revision_implementation".into();
    let rendered = claude_md_for(&input);
    assert!(
        rendered.contains("end the run with `\"$BOSS_BIN\" propose done --outcome blocked --summary \"...\"`"),
        "slim worker rules must point blocked no-changes-needed cases to the done declaration; got:\n{rendered}",
    );
    assert!(
        rendered.contains("propose done --outcome blocked --summary \"<blocker>\""),
        "slim revision rules must teach the done declaration; got:\n{rendered}",
    );
    assert!(
        !rendered.contains("[blocked] reason="),
        "slim worker rules must not teach the retired blocked marker; got:\n{rendered}",
    );
    assert!(
        rendered.contains("## Write questions for someone arriving cold"),
        "slim question guidance must render without the normal protocol; got:\n{rendered}",
    );
    assert!(
        rendered.contains("A declaration that carries a question is its own blocker record: do NOT also file `\"$BOSS_BIN\" propose blocked`"),
        "slim question guidance must retain the no-double-filing propose blocked sentence; got:\n{rendered}",
    );
}

/// The generated rules file is read by every standard worker, so it must not
/// teach the engine's internal vocabulary any more than the prompt does (see
/// `crate::prose_vocabulary`).
#[test]
fn claude_md_avoids_internal_vocabulary() {
    for draft_pr_mode in [false, true] {
        let mut input = sample_input();
        input.draft_pr_mode = draft_pr_mode;
        let rendered = claude_md_for(&input);
        crate::prose_vocabulary::assert_no_forbidden_prose(
            &format!("worker rules (draft_pr_mode={draft_pr_mode})"),
            &rendered,
        );
    }
}

#[test]
fn static_question_contract_lives_in_generated_rules() {
    let input = sample_input();
    let rendered = claude_md_for(&input);
    for rule in [
        "## Write questions for someone arriving cold",
        "Context:\n",
        "Yes:\n",
        "No:\n",
        "Exceeding the `change/file-count` limit",
        "Recommendation:\n",
        "Details:\n",
        "no internal symbols",
        "check the task description for recorded approval",
        "rough size",
        "\"No = remain blocked\" is not a real choice",
        "Never truncate evidence",
        "Before submitting",
        "This writing contract does not change when a question is warranted",
    ] {
        assert!(rendered.contains(rule), "missing question rule: {rule}");
    }
    for contract in [
        "Questions containing execution ids or task ids",
        "human-only external action",
        "never manual board work",
        "an option label that speaks as \"I\" is refused",
        "--same-as <id>",
        "keep the answer options compatible",
        "Only listed questions can be reused",
        "binds board actions",
        "one you asked yourself",
        "--split-clunky-reason",
        "ceil(limit * 1.2)",
        "Far-over changes always split",
        "Why no split:",
    ] {
        assert!(rendered.contains(contract), "missing question contract: {contract}");
    }
    assert!(!rendered.contains("Worked example"));
    assert!(!rendered.contains("## Running Boss itself"));
    assert!(!rendered.contains("bazel run //tools/boss/"));
}

#[test]
fn grok_restricted_kinds_are_taught_the_bare_boss_spelling() {
    use super::super::worker_boss_invocation;
    for kind in [
        WorkerKind::AnswerAgent,
        WorkerKind::ReviewGuide,
        WorkerKind::Progression,
    ] {
        let mut input = sample_input();
        input.worker_kind = kind.clone();
        let rendered = render_claude_md_with_invocation(
            &input,
            &ClaudeDriver.agent_rules_preamble(false),
            ClaudeDriver.descriptor().config_dir,
            worker_boss_invocation("grok", &kind),
        );
        match kind {
            WorkerKind::AnswerAgent => {
                assert!(
                    rendered.contains("boss comment reply"),
                    "answer agent submit verb is already the bare spelling: {rendered}"
                );
            }
            WorkerKind::ReviewGuide => {
                assert!(
                    rendered.contains("`boss "),
                    "review guide must be taught bare boss: {rendered}"
                );
                assert!(
                    !rendered.contains("$BOSS_BIN"),
                    "Grok review guide must not be taught $BOSS_BIN: {rendered}"
                );
            }
            WorkerKind::Progression => {
                assert!(rendered.contains("`boss propose`"), "{rendered}");
                assert!(
                    !rendered.contains("$BOSS_BIN"),
                    "Grok progression must not be taught $BOSS_BIN: {rendered}"
                );
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn question_contract_requires_standard_worker() {
    for kind in WorkerKind::ALL {
        let mut input = sample_input();
        input.worker_kind = kind.clone();
        let rendered = claude_md_for(&input);
        assert_eq!(
            rendered.contains("## Write questions for someone arriving cold"),
            *kind == WorkerKind::Standard
        );
        assert!(!rendered.contains("### Write questions"));
    }
}

#[test]
fn shared_publication_and_ci_policy_lives_in_worker_rules() {
    let rendered = claude_md_for(&sample_input());
    for rule in [
        "Do not babysit CI",
        "SUCCESS, NEUTRAL, or SKIPPED",
        "CI-fix revision is no substitute",
        "jj diff -r @",
        "A final response alone does not declare completion",
        "check must be classified using the CI failure classification below",
    ] {
        assert!(rendered.contains(rule), "missing shared policy: {rule}");
    }
}

#[test]
fn compact_instructions_keep_the_named_parts_and_are_the_only_difference() {
    let untreated = claude_md_for(&sample_input());
    let treated = with_compact_instructions(untreated.clone());
    assert!(
        !untreated.contains(COMPACT_INSTRUCTIONS_HEADING),
        "the kind-specific renderer leaves compact instructions to the write path"
    );
    assert_eq!(
        with_compact_instructions(treated.clone()),
        treated,
        "applying compact instructions twice must not duplicate the block"
    );
    assert!(treated.contains(COMPACT_INSTRUCTIONS_HEADING));
    for wanted in [
        "execution context",
        "task description",
        "open checklist",
        "done-declaration command",
        r#"`"$BOSS_BIN" propose done`"#,
        "verbatim",
    ] {
        assert!(treated.contains(wanted), "missing {wanted}");
    }
    let lowered = treated.to_lowercase();
    for hidden in ["experiment", "treatment", "control arm", "worker_autocompact", "a/b"] {
        assert!(!lowered.contains(hidden), "the worker must not be told about {hidden}");
    }
    let prefix = untreated.strip_suffix('\n').unwrap_or(&untreated);
    let suffix = treated
        .strip_prefix(prefix)
        .expect("treated rules must preserve untreated rules verbatim as a prefix");
    assert!(
        suffix.starts_with(&format!("\n{COMPACT_INSTRUCTIONS_HEADING}\n\n")),
        "added suffix must begin with the compact-instructions heading"
    );
    assert_eq!(
        suffix.matches("\n## ").count(),
        1,
        "added suffix must contain only the compact-instructions section"
    );
}

#[test]
fn compact_instructions_are_added_for_claude_only() {
    let rules = "# rules\n".to_owned();
    assert!(with_compact_instructions_for_driver(rules.clone(), "claude").contains(COMPACT_INSTRUCTIONS_HEADING));
    assert_eq!(with_compact_instructions_for_driver(rules.clone(), "codex"), rules);
}

#[test]
fn compact_instructions_apply_to_every_worker_kind() {
    for kind in WorkerKind::ALL {
        let mut input = sample_input();
        input.worker_kind = kind.clone();
        let untreated = claude_md_for(&input);
        let treated = with_compact_instructions(untreated.clone());
        assert!(
            treated.contains(COMPACT_INSTRUCTIONS_HEADING),
            "{kind:?} must carry compact instructions"
        );
        assert!(
            !untreated.contains(COMPACT_INSTRUCTIONS_HEADING),
            "{kind:?} kind-specific renderer must leave compact instructions to the write path"
        );
    }
}

#[test]
fn worker_rules_teach_effort_escalation_command_for_every_kind_and_driver() {
    use super::super::worker_boss_invocation;
    let registry = crate::driver::DriverRegistry::default();
    let mut cases: Vec<(WorkerKind, bool, bool)> = WorkerKind::ALL
        .iter()
        .cloned()
        .map(|kind| (kind, false, false))
        .collect();
    cases.push((WorkerKind::Reviewer, true, false));
    cases.push((WorkerKind::Reviewer, false, true));
    for slug in registry.slugs() {
        let driver = registry.require(slug).expect("driver registered");
        let preamble = driver.agent_rules_preamble(true);
        let config_dir = driver.descriptor().config_dir;
        for (kind, is_supervisor, is_post_merge) in &cases {
            let mut input = sample_input();
            input.worker_kind = kind.clone();
            input.is_review_supervisor = *is_supervisor;
            input.is_post_merge_reviewer = *is_post_merge;

            let boss = worker_boss_invocation(slug, kind);
            let rendered = render_claude_md_with_invocation(&input, &preamble, config_dir, boss);
            let expected =
                format!("{boss} propose effort-escalation --level <trivial|small|medium|large|max> --reason \"<why>\"");
            assert!(
                rendered.contains(&expected),
                "driver={slug} kind={kind:?} supervisor={is_supervisor} post_merge={is_post_merge} \
                 must teach `{expected}`:\n{rendered}"
            );
            assert!(
                rendered.contains("Automatic application stops at `large`"),
                "driver={slug} kind={kind:?} must teach that auto-apply stops at large"
            );
            assert!(
                rendered.contains("only a human can set `max`"),
                "driver={slug} kind={kind:?} must teach that max is human-only"
            );
            assert!(
                !rendered.contains("[effort-escalation]"),
                "driver={slug} kind={kind:?} must not teach the retired text marker"
            );
        }
    }
}

/// Implementation workers (every Standard execution kind, every driver, both
/// checkleft-preamble variants) carry the shared-machine load rule. Read-only
/// kinds omit it: they never run builds or contention tests.
#[test]
fn implementation_worker_rules_forbid_deliberate_host_overload() {
    use super::super::worker_boss_invocation;
    use boss_protocol::ExecutionKind;
    let registry = crate::driver::DriverRegistry::default();
    let rule = crate::prompt_fragments::shared_machine_load_rules();
    let heading = crate::prompt_fragments::SHARED_MACHINE_LOAD_HEADING;
    for slug in registry.slugs() {
        let driver = registry.require(slug).expect("driver registered");
        let config_dir = driver.descriptor().config_dir;
        for pinned in [true, false] {
            let preamble = driver.agent_rules_preamble(pinned);
            for kind in ExecutionKind::ALL {
                let worker_kind = worker_kind_for_execution(kind);
                let mut input = sample_input();
                input.execution_kind = kind.as_str().to_owned();
                input.worker_kind = worker_kind.clone();
                let boss = worker_boss_invocation(slug, &worker_kind);
                let rendered = render_claude_md_with_invocation(&input, &preamble, config_dir, boss);
                if worker_kind == WorkerKind::Standard {
                    assert!(
                        rendered.contains(rule),
                        "driver={slug} pinned={pinned} kind={kind:?} must embed the shared-machine rule verbatim"
                    );
                } else {
                    assert!(
                        !rendered.contains(heading),
                        "driver={slug} pinned={pinned} kind={kind:?} is not an implementation worker and must omit the shared-machine rule"
                    );
                }
            }
        }
        for (is_supervisor, is_post_merge) in [(true, false), (false, true)] {
            let mut input = sample_input();
            input.worker_kind = WorkerKind::Reviewer;
            input.is_review_supervisor = is_supervisor;
            input.is_post_merge_reviewer = is_post_merge;
            let preamble = driver.agent_rules_preamble(true);
            let boss = worker_boss_invocation(slug, &WorkerKind::Reviewer);
            let rendered = render_claude_md_with_invocation(&input, &preamble, config_dir, boss);
            assert!(
                !rendered.contains(heading),
                "driver={slug} reviewer supervisor={is_supervisor} post_merge={is_post_merge} must omit the shared-machine rule"
            );
        }
    }
}

#[test]
fn claude_md_steers_blocked_revision_to_terminal_evidence_declaration() {
    let mut input = sample_input();
    input.execution_kind = "revision_implementation".into();
    let rendered = claude_md_for(&input);
    assert!(
        rendered.contains("propose done --outcome blocked --summary \"<blocker>\"")
            && rendered.contains("--blocked-command-evidence-file"),
        "worker rules, both seams on: must steer a run-ending block to propose done; got:\n{rendered}",
    );
    assert!(
        rendered.contains("do not also file `propose blocked` for it"),
        "worker rules: a terminal declaration must not also create a live blocker; got:\n{rendered}",
    );
    assert!(
        !rendered.contains("[blocked] reason=\"<specific question>\""),
        "worker rules, both seams on: must not teach the marker as the primary channel; got:\n{rendered}",
    );
}
