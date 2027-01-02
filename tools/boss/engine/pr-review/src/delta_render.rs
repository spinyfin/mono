//! Delta re-review brief renderer for single-reviewer repeat pre-merge rounds.
//!
//! Used for review rounds after the first when a PR runs a single Light-tier
//! reviewer with no consolidating supervisor. The brief carries:
//!
//! 1. The prior round's findings, asking the reviewer to mark each resolved or
//!    unresolved and carry unresolved items forward in `findings`.
//! 2. The delta diff since the last reviewed commit (embedded when within the
//!    line cap, otherwise an explicit compare/`jj diff` command).
//! 3. The PR's full changed-file list.
//! 4. Delta-only scoping (replacing the broad whole-PR re-review wording) paired
//!    with one explicit whole-PR duplication check over the changed-file list.
//!
//! This module takes only plain review inputs and never sees an experiment key.

use crate::brief::ReviewBriefPacket;
use crate::render::{
    KILL_SWITCH_RUBRIC, MIRROR_TESTS_RUBRIC, ReviewerReportDestination, render_merged_parent_deletion_block,
};
use crate::types::{
    PrReviewContext, RemediationReviewContext, ReviewFinding, ReviewFindingCategory, ReviewFindingSeverity, ReviewScope,
};

/// One finding from the immediately preceding pre-merge review round.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct PriorReviewFinding {
    /// Stable finding id from the prior verdict (e.g. `C1`), when available.
    pub id: Option<String>,
    pub severity: ReviewFindingSeverity,
    pub category: ReviewFindingCategory,
    pub file: String,
    pub location: Option<String>,
    pub title: String,
    pub detail: String,
}

/// Summary and findings carried forward from the prior pre-merge review round.
#[derive(Debug, Clone, PartialEq, Eq, Default, bon::Builder)]
#[builder(on(String, into))]
pub struct PriorReviewRound {
    /// Head SHA the prior round reviewed, when recorded.
    pub head_sha: Option<String>,
    /// Prior round's overall assessment, when recorded.
    pub summary: Option<String>,
    /// Structured findings from the prior round's `SupervisorVerdict`.
    #[builder(default)]
    pub findings: Vec<PriorReviewFinding>,
    /// Rendered revision instructions from a legacy single-reviewer pass when
    /// no structured verdict payload exists on record.
    pub legacy_revision_instructions: Option<String>,
}

/// Inputs specific to a delta re-review round, paired with [`PrReviewContext`].
#[derive(Debug, Clone, Default, bon::Builder)]
#[builder(on(String, into))]
pub struct DeltaRereviewContext {
    /// Findings from the prior pre-merge review round, if available in storage.
    pub prior_round: Option<PriorReviewRound>,
    /// Unified diff from `last_reviewed_sha` to `target_sha` when pre-fetched
    /// and within the embedding line cap.
    pub delta_diff_content: Option<String>,
    /// Fallback `last_reviewed_sha` from the PR's review-cycle state, used when
    /// GitHub metadata (`PrReviewContext`) could not be pre-fetched and no
    /// prior verdict row recorded a head SHA.
    pub last_reviewed_sha: Option<String>,
    /// The last reviewed commit is no longer a clean ancestor of the target
    /// (rebase, amend, force-push, or a base-branch merge in between), so a
    /// compare against it is not a trustworthy delta. `delta_diff_content`
    /// then holds the full PR diff, and the brief says so.
    #[builder(default)]
    pub history_rewritten: bool,
    /// Present when an automatic merge-flow remediation (conflict resolution,
    /// rebase, or CI fix) pushed `target_sha` after a merge was requested on an
    /// approved head. Overrides full-PR rewritten-history fallback and scopes
    /// the review strictly to the remediation's own diff.
    pub remediation_review: Option<RemediationReviewContext>,
}

/// Compose the initial prompt for a single-reviewer delta re-review round.
///
/// The reviewer operates read-only and submits a single `SupervisorVerdict`
/// JSON directly through `boss propose review-verdict` (`phase: "pre_merge"`,
/// `sources: ["claude"]`, `contradictions: []`, no `rejected` entries).
pub fn render_delta_rereviewer_initial_prompt(
    brief: &ReviewBriefPacket,
    destination: &ReviewerReportDestination,
    scope: ReviewScope,
    ctx: Option<&PrReviewContext>,
    delta: &DeltaRereviewContext,
    repo_slug: &str,
) -> String {
    let brief_block = crate::brief::render_brief_packet_block(brief);
    let target_sha = destination.target_sha.as_str();
    let pr_url = destination.pr_url.as_str();
    let pr_ref = ctx
        .map(|c| c.pr_number.to_string())
        .or_else(|| pr_url.rsplit('/').next().filter(|s| !s.is_empty()).map(str::to_owned))
        .unwrap_or_else(|| pr_url.to_owned());

    let remediation = delta
        .remediation_review
        .as_ref()
        .or_else(|| ctx.and_then(|c| c.remediation_review.as_ref()));

    let last_reviewed_sha = remediation
        .map(|r| r.approved_head_sha.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ctx.and_then(|c| c.last_reviewed_sha.as_deref())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            delta
                .prior_round
                .as_ref()
                .and_then(|r| r.head_sha.as_deref())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| delta.last_reviewed_sha.as_deref().filter(|s| !s.is_empty()));

    let pr_metadata_block = render_pr_metadata_block(ctx, target_sha, last_reviewed_sha);
    if remediation.is_some() {
        return render_remediation_delta_rereviewer_prompt(
            brief,
            destination,
            scope,
            ctx,
            delta,
            &pr_metadata_block,
            repo_slug,
        );
    }
    let independent_exception_block = ctx
        .and_then(|c| c.broken_main_test_exception.as_ref())
        .map(|exc| render_broken_main_test_exception_block_for_role(exc, BrokenMainPromptRole::Verdict))
        .unwrap_or_default();
    let broken_main_schema_tail = if ctx.is_some_and(|c| c.broken_main_test_exception.is_some()) {
        ",\n  \"broken_main_test_fix_approved\": false"
    } else {
        ""
    };
    let prior_findings_block = render_prior_findings_block(delta.prior_round.as_ref(), delta.history_rewritten);
    let (delta_diff_step, embedded_delta_diff_section) = render_delta_diff_sections(
        delta.delta_diff_content.as_deref(),
        delta.history_rewritten,
        last_reviewed_sha,
        target_sha,
        &pr_ref,
        repo_slug,
    );
    let merged_parent_deletion_block = ctx
        .map(|c| render_merged_parent_deletion_block(&c.merged_parent_deletions))
        .unwrap_or_default();
    let supersession_flag_block = ctx
        .map(|c| crate::blocks::render_supersession_flag_block(&c.supersession_flags))
        .unwrap_or_default();
    let boss_construct_sweep_block = ctx
        .map(|c| crate::blocks::render_boss_construct_sweep_block(&c.boss_construct_refs))
        .unwrap_or_default();
    let rubric = render_delta_rubric_section(&scope, delta.history_rewritten);
    let verdict_submission_block =
        crate::blocks::render_verdict_submission_block(&destination.batch_id, &destination.body_path);
    let repo_rule_precedence = crate::blocks::REPO_RULE_PRECEDENCE_GUIDANCE;

    let last_sha_label = last_reviewed_sha
        .map(|sha| format!("`{sha}`"))
        .unwrap_or_else(|| "the last reviewed commit".to_owned());

    let (title, intro, scope_section, verify_step, clean_subject, summary_placeholder) = if delta.history_rewritten {
        (
            "# PR re-review (history rewritten — full PR diff)",
            format!(
                "You are the sole reviewer for a repeat pre-merge review round. The PR's \
                 history was rewritten since {last_sha_label} (rebase, amend, force-push, \
                 or a base-branch merge), so a compare against the last reviewed commit \
                 cannot be trusted. Your job is to verify the prior round's findings, \
                 review the **full current PR diff**, run one explicit whole-PR \
                 duplication check over the changed-file list, and submit a single \
                 structured `SupervisorVerdict` JSON directly (there is no second \
                 reviewer and no separate supervisor). {BASE_BRANCH_SCOPE_NOTE}"
            ),
            format!(
                "## Full-PR re-review scope (history rewritten)\n\
                 \n\
                 1. **Verify every prior finding first.** For each item in **Prior round \
                    findings** above, inspect the full PR diff and current workspace to \
                    determine whether it is **resolved** or **unresolved**. In your \
                    verdict's `summary`, state the disposition of each prior finding \
                    explicitly (for example: `C1: resolved; C2: unresolved — ...`). Any \
                    prior finding that is still unresolved MUST be included in your \
                    `findings` list so it remains actionable.\n\
                 2. **Review the full current PR diff.** Because history was rewritten \
                    since {last_sha_label}, do not restrict your review to an old-head \
                    compare. Apply the rubric below to the full current PR diff and the \
                    revision ask. {BASE_BRANCH_SCOPE_NOTE}\n\
                 3. **Whole-PR duplication check — REQUIRED (one explicit step).** Before \
                    concluding the PR is clean, scan the full **Changed files** list above \
                    for whole-PR duplication defects — specifically, whether a refactor, \
                    move, or crate/module extraction left duplicate copies of the same \
                    module, type, helper, or file tree in the PR (for example, an old copy \
                    left behind alongside a newly extracted crate or module). Check any \
                    suspicious file pairs in the workspace and raise a `category: \
                    \"duplication\"` finding for any confirmed duplicate."
            ),
            "3. Check each prior finding against the full PR diff and workspace and record whether \
             each one is resolved or unresolved.",
            "the full PR diff is clean",
            "<prior finding dispositions (resolved/unresolved) + concise full-PR assessment>",
        )
    } else {
        (
            "# Delta PR re-review",
            format!(
                "You are the sole reviewer for a repeat pre-merge review round. Earlier \
                 round(s) already reviewed this PR up to {last_sha_label}. Your job is to \
                 verify the prior round's findings, review **only the delta** since \
                 {last_sha_label}, run one explicit whole-PR duplication check over the \
                 changed-file list, and submit a single structured `SupervisorVerdict` \
                 JSON directly (there is no second reviewer and no separate supervisor)."
            ),
            format!(
                "## Delta-only review scope\n\
                 \n\
                 1. **Verify every prior finding first.** For each item in **Prior round \
                    findings** above, inspect the delta and current workspace to determine \
                    whether it is **resolved** or **unresolved**. In your verdict's \
                    `summary`, state the disposition of each prior finding explicitly (for \
                    example: `C1: resolved; C2: unresolved — ...`). Any prior finding that \
                    is still unresolved MUST be included in your `findings` list so it \
                    remains actionable.\n\
                 2. **Review only the delta since {last_sha_label}.** Do not re-review \
                    unchanged parts of the PR that earlier rounds already accepted unless \
                    the new commits modify or break them. Apply the rubric below to the \
                    new/changed hunks and the revision ask.\n\
                 3. **Whole-PR duplication check — REQUIRED (one explicit step).** Before \
                    concluding the PR is clean, scan the full **Changed files** list above \
                    for whole-PR duplication defects that a delta-only diff cannot see — \
                    specifically, whether a refactor, move, or crate/module extraction \
                    left duplicate copies of the same module, type, helper, or file tree \
                    in the PR (for example, an old copy left behind alongside a newly \
                    extracted crate or module). Check any suspicious file pairs in the \
                    workspace and raise a `category: \"duplication\"` finding for any \
                    confirmed duplicate. Keep all other scrutiny scoped strictly to the \
                    delta and the prior findings."
            ),
            "3. Check each prior finding against the delta and workspace and record whether \
             each one is resolved or unresolved.",
            "the delta is clean",
            "<prior finding dispositions (resolved/unresolved) + concise delta assessment>",
        )
    };

    format!(
        "{title}\n\
         \n\
         {intro}\n\
         \n\
         You MUST NOT change the PR in any way: no commits, no pushes, no `gh` writes, no \
         edits to repo files or branches, no comments on GitHub. You operate **read-only** \
         on the PR. The ONE write you make is your verdict JSON body file and the single \
         local `\"$BOSS_BIN\" propose review-verdict` call below.\n\
         \n\
         ## `gh` requires `--repo` in this workspace\n\
         \n\
         This repo is `{repo_slug}`. `gh` cannot auto-detect the repo in a jj workspace \
         (there is no `.git` directory at the root — only `.jj/`). Pass `--repo {repo_slug}` \
         on every `gh` command (`gh pr view`, `gh pr diff`, `gh api`, etc.).\n\
         \n\
         ## PR under review\n\
         \n\
         {brief_block}\
         **PR:** {pr_url}\n\
         {pr_metadata_block}\n\
         {independent_exception_block}\
         {prior_findings_block}\
         {scope_section}\n\
         \n\
         {merged_parent_deletion_block}\
         {supersession_flag_block}\
         {boss_construct_sweep_block}\
         {repo_rule_precedence}\
         {required_changes_guidance}\
         ## Review steps\n\
         \n\
         1. Your workspace is already checked out to `{target_sha}` — read changed files \
            directly with `Read`, `cat`, `grep`, etc.\n\
         {delta_diff_step}\
         {verify_step}\n\
         4. Run the single **Whole-PR duplication check** over the full **Changed files** \
            list above.\n\
         5. Submit your `SupervisorVerdict` JSON using **Required output** below.\n\
         \n\
         {embedded_delta_diff_section}\
         {rubric}\n\
         ## Scope gate\n\
         \n\
         {scope_gate_guidance}\n\
         {scope_disposition_guidance}\n\
         Prior-round findings that were held for a scope decision are not listed above; \
         do not carry them forward or re-raise them.\n\
         \n\
         ## `revision_warranted`\n\
         \n\
         Set to `true` when there is at least one finding at `critical`/`high` severity, \
         or any finding with `category: \"regression\"`, `\"duplication\"`, \
         `\"deferred_scope\"`, or `\"agent_isms\"`, at medium severity or above on automatic pre-merge reviews; \
         lower findings are posted as a comment. Explicit manual and post-merge reviews use separate gates. Rate \
         severity by real impact. Set to `false` \
         when every prior finding is resolved and {clean_subject} (or has only \
         `medium`/`low` non-gating observations).\n\
         \n\
         {verdict_submission_block}\
         \n\
         This is static analysis only. Do not run builds, tests, formatters, generators, or\n\
         executable code.\n\
         \n\
         Schema:\n\
         \n\
         ```jsonc\n\
         {{\n\
           \"batch_id\": \"{batch_id}\",\n\
           \"pr_url\": \"{pr_url}\",\n\
           \"target_sha\": \"{target_sha}\",\n\
           \"phase\": \"pre_merge\",\n\
           \"summary\": \"{summary_placeholder}\",\n\
           \"revision_warranted\": false,\n\
           \"findings\": [\n\
             {{\n\
               \"id\": \"C1\",\n\
               \"severity\": \"critical | high | medium | low\",\n\
               \"category\": \"correctness | regression | architecture | readability | tests | edgecase | duplication | deferred_scope | agent_isms\",\n\
               \"confidence\": \"high | medium | low\",\n\
               \"file\": \"path/to/file.rs\",\n\
               \"location\": \"fn foo, ~L42\",\n\
               \"title\": \"<short scannable title>\",\n\
               \"detail\": \"<concrete description + what to change>\",\n\
               \"sources\": [\"claude\"]\n\
               // add \"required_changes\": [\"<change>\", \"<change>\"] only when the finding needs two or more changes\n\
               // set `scope_expanding`: true and `scope_reason`: \"A+C\" only for A–D scope-expanding fixes\n\
               // set `required_resolution`: \"scope_disposition\" and `resolution_rationale` only when the finding accepts a recorded disposition instead of a code change\n\
             }}\n\
           ],\n\
           \"contradictions\": []{broken_main_schema_tail}\n\
         }}\n\
         ```\n\
         \n\
         `findings` may be empty when every prior finding is resolved and {clean_subject}. \
         `contradictions` is always `[]` here — there is no second reviewer to disagree \
         with. Give every finding a unique `id` (`C1`, `C2`, ...); `sources` on every \
         finding must be exactly `[\"claude\"]`; omit `location` when it does not apply. Omit \
         `scope_expanding` and `scope_reason` unless the finding is scope-expanding under A–D; \
         when it is, both are required and `scope_reason` is unique letters A–D joined by `+`. \
         There are no separate leaf reports in a single-reviewer re-review, so omit \
         `rejected`.\n",
        title = title,
        intro = intro,
        repo_slug = repo_slug,
        brief_block = brief_block,
        pr_url = pr_url,
        pr_metadata_block = pr_metadata_block,
        prior_findings_block = prior_findings_block,
        scope_section = scope_section,
        merged_parent_deletion_block = merged_parent_deletion_block,
        supersession_flag_block = supersession_flag_block,
        boss_construct_sweep_block = boss_construct_sweep_block,
        repo_rule_precedence = repo_rule_precedence,
        required_changes_guidance = crate::blocks::REQUIRED_CHANGES_GUIDANCE,
        target_sha = target_sha,
        delta_diff_step = delta_diff_step,
        verify_step = verify_step,
        embedded_delta_diff_section = embedded_delta_diff_section,
        rubric = rubric,
        scope_gate_guidance = crate::scope_gate_prompt::SCOPE_GATE_GUIDANCE,
        scope_disposition_guidance = crate::scope_gate_prompt::SCOPE_DISPOSITION_GUIDANCE,
        clean_subject = clean_subject,
        summary_placeholder = summary_placeholder,
        verdict_submission_block = verdict_submission_block,
        batch_id = destination.batch_id,
    )
}

fn render_pr_metadata_block(
    ctx: Option<&PrReviewContext>,
    target_sha: &str,
    last_reviewed_sha: Option<&str>,
) -> String {
    let base_line = ctx
        .map(|c| format!("**Base commit:** `{}`  \n", c.base_sha))
        .unwrap_or_default();
    let last_line = match last_reviewed_sha {
        Some(sha) => format!("**Last reviewed commit:** `{sha}`  \n"),
        None => "**Last reviewed commit:** *(unavailable)*  \n".to_owned(),
    };
    let head_line = format!("**Head commit:** `{target_sha}`  \n");
    let files_block = match ctx {
        Some(c) if !c.changed_files.is_empty() => {
            let files = c
                .changed_files
                .iter()
                .map(|f| format!("- `{f}`"))
                .collect::<Vec<_>>()
                .join("\n");
            format!("**Changed files ({}):**\n{files}\n", c.changed_files.len())
        }
        _ => "**Changed files:** *(unavailable — inspect with `gh pr view --json files`)*\n".to_owned(),
    };
    format!("{base_line}{last_line}{head_line}{files_block}")
}

fn render_prior_findings_block(prior_round: Option<&PriorReviewRound>, history_rewritten: bool) -> String {
    let mut out = String::from("## Prior round findings\n\n");
    let Some(round) = prior_round else {
        if history_rewritten {
            out.push_str(
                "No prior-round findings are recorded in storage for this PR. Review the full \
                 current PR diff and the revision ask above.\n\n",
            );
        } else {
            out.push_str(
                "No prior-round findings are recorded in storage for this PR. Review the delta \
                 since the last reviewed commit and the revision ask above.\n\n",
            );
        }
        return out;
    };
    if let Some(sha) = round.head_sha.as_deref().filter(|s| !s.is_empty()) {
        out.push_str(&format!("**Prior reviewed commit:** `{sha}`\n\n"));
    }
    if let Some(summary) = round.summary.as_deref().filter(|s| !s.trim().is_empty()) {
        out.push_str(&format!("**Prior review summary:** {}\n\n", summary.trim()));
    }
    if !round.findings.is_empty() {
        out.push_str(
            "Mark each finding below **resolved** or **unresolved** in your verdict summary, \
             and include every still-unresolved finding in `findings`:\n\n",
        );
        for (index, finding) in round.findings.iter().enumerate() {
            let default_id = format!("F{}", index + 1);
            let id = finding.id.as_deref().unwrap_or(&default_id);
            let loc = finding
                .location
                .as_deref()
                .map(|l| format!(" ({l})"))
                .unwrap_or_default();
            out.push_str(&format!(
                "### `{id}` [{severity}] {title}\n\
                 **File:** `{file}`{loc}  \n\
                 **Category:** {category}\n\n\
                 {detail}\n\n",
                severity = finding.severity.as_str(),
                title = finding.title,
                file = finding.file,
                category = finding.category.as_str(),
                detail = finding.detail,
            ));
        }
    } else if let Some(instructions) = round
        .legacy_revision_instructions
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        out.push_str(
            "The prior round produced the revision instructions below. Mark each item \
             **resolved** or **unresolved** in your verdict summary, and carry every \
             still-unresolved item forward in `findings`:\n\n",
        );
        out.push_str(instructions.trim());
        out.push_str("\n\n");
    } else if history_rewritten {
        out.push_str(
            "The prior review round recorded no findings (clean pass). Review the full \
             current PR diff and the single whole-PR duplication check.\n\n",
        );
    } else {
        out.push_str(
            "The prior review round recorded no findings (clean pass). Focus on the delta \
             pushed since then and the single whole-PR duplication check.\n\n",
        );
    }
    out
}

/// Reviewer note that applies to every delta brief: upstream changes that
/// arrived through the base branch were not written by this PR.
const BASE_BRANCH_SCOPE_NOTE: &str = "Changes that came in from the base branch (a rebase onto, or merge of, the \
     base) are out of scope: do not raise findings against upstream code this PR did not write.";

fn render_delta_diff_sections(
    diff: Option<&str>,
    history_rewritten: bool,
    last_reviewed_sha: Option<&str>,
    target_sha: &str,
    pr_ref: &str,
    repo_slug: &str,
) -> (String, String) {
    if history_rewritten {
        let rewritten_note = format!(
            "The PR's history was rewritten since the last review (rebase, amend, force-push, or a \
             base-branch merge), so a delta against the last reviewed commit would be misleading. \
             Review the **full PR diff** instead and verify the prior findings against it. \
             {BASE_BRANCH_SCOPE_NOTE}"
        );
        if let Some(diff) = diff {
            let step = "2. The PR history was rewritten, so the **full PR diff** is pre-embedded in \
                        **Full PR diff** below — no need to fetch it separately.\n"
                .to_owned();
            let section =
                format!("## Full PR diff (history rewritten)\n\n{rewritten_note}\n\n```diff\n{diff}\n```\n\n");
            return (step, section);
        }
        let step = format!(
            "2. The PR history was rewritten since the last review, so do NOT diff against the last \
             reviewed commit. Fetch the full PR diff (`gh pr diff {pr_ref} --repo {repo_slug}`) and review \
             it, verifying the prior findings against it. {BASE_BRANCH_SCOPE_NOTE}\n"
        );
        return (step, String::new());
    }

    if let Some(diff) = diff {
        let step = "2. The delta diff since the last reviewed commit is pre-embedded in \
                    **Delta diff** below — no need to fetch it separately.\n"
            .to_owned();
        let section = format!(
            "## Delta diff\n\
             \n\
             Pre-fetched diff since the last reviewed commit. Review only these changes \
             (plus the prior findings and the one whole-PR duplication check). \
             {BASE_BRANCH_SCOPE_NOTE}\n\
             \n\
             ```diff\n\
             {diff}\n\
             ```\n\
             \n"
        );
        return (step, section);
    }

    let step = match last_reviewed_sha {
        Some(last_sha) => format!(
            "2. Fetch the delta diff since `{last_sha}`: \
             `gh api repos/{repo_slug}/compare/{last_sha}...{target_sha} -H \"Accept: application/vnd.github.diff\"`. \
             Check first that `{last_sha}` is still an ancestor of `{target_sha}` (the compare `status` is \
             `ahead`); if the PR was rebased, amended or had its base merged in, review the full PR diff \
             (`gh pr diff {pr_ref} --repo {repo_slug}`) instead. {BASE_BRANCH_SCOPE_NOTE}\n"
        ),
        None => format!(
            "2. Fetch the PR diff (`gh pr diff {pr_ref} --repo {repo_slug}`) and inspect recent commits \
             with `jj log -R <workspace>`.\n"
        ),
    };
    (step, String::new())
}

fn render_delta_rubric_section(scope: &ReviewScope, history_rewritten: bool) -> String {
    match (scope, history_rewritten) {
        (ReviewScope::Code, true) => format!(
            "## Full-PR re-review rubric — code PR\n\
             \n\
             Apply a **high bar** on the full current PR diff and prior findings: push back \
             only on real problems, not stylistic preferences. Every finding must name a \
             file and state **concretely what to change**. {BASE_BRANCH_SCOPE_NOTE}\n\
             \n\
             Check the full PR diff for:\n\
             \n\
             - **Unresolved prior findings** — prior findings that were skipped, only \
               partially fixed, or deferred with a TODO/follow-up instead of fixed.\n\
             - **Correctness and edge cases** (`correctness`, `edgecase`) — bugs, broken \
               invariants, mishandled errors, or races in the PR.\n\
             - **Regressions and deletions** (`regression`) — functionality or merged-parent \
               surfaces dropped by the PR without a verified design-doc citation.\n\
             - **Whole-PR duplication** (`duplication`) — run the single explicit check over \
               the **Changed files** list for left-behind duplicate copies/modules, plus any \
               duplicated infrastructure introduced by the PR.\n\
             - **Deferred-scope hygiene** (`deferred_scope`) — task or revision-ask items \
               silently dropped or deferred only in prose without an engine-recorded \
               `propose deferred-scope` declaration (manual/interactive verification a headless \
               worker cannot perform is exempt with a plain prose note).\n\
             - **Agent-isms** (`agent_isms`) — bare Boss work-item ids (`T<n>`/`P<n>`), \
               \"the operator\"/actor references, or lineage-narrating code comments added by \
               the PR.\n\
             - **Tests** (`tests`) — missing or weakened tests for behaviour changed by the \
               PR.\n\
             {MIRROR_TESTS_RUBRIC}\
             {KILL_SWITCH_RUBRIC}"
        ),
        (ReviewScope::DocsOnly, true) => format!(
            "## Full-PR re-review rubric — docs-only PR\n\
             \n\
             This PR contains only documentation files. Apply the **light rubric** to the \
             full current PR diff and prior findings — skip code-review concerns. \
             {BASE_BRANCH_SCOPE_NOTE}\n\
             \n\
             - Confirm each prior finding is resolved or carry it forward.\n\
             - Check the full PR diff for structure, completeness, internal consistency, and \
               required design-doc sections where applicable.\n\
             - Run the single **Whole-PR duplication check** over the **Changed files** list \
               to confirm no duplicate document copy was left behind.\n"
        ),
        (ReviewScope::Code, false) => format!(
            "## Delta review rubric — code PR\n\
             \n\
             Apply a **high bar** on the delta and prior findings: push back only on real \
             problems, not stylistic preferences. Every finding must name a file and state \
             **concretely what to change**.\n\
             \n\
             Check the delta for:\n\
             \n\
             - **Unresolved prior findings** — prior findings that were skipped, only \
               partially fixed, or deferred with a TODO/follow-up instead of fixed.\n\
             - **Correctness and edge cases** (`correctness`, `edgecase`) — bugs, broken \
               invariants, mishandled errors, or new races introduced by the delta.\n\
             - **Regressions and deletions** (`regression`) — functionality or merged-parent \
               surfaces dropped by the delta without a verified design-doc citation.\n\
             - **Whole-PR duplication** (`duplication`) — run the single explicit check over \
               the **Changed files** list for left-behind duplicate copies/modules, plus any \
               duplicated infrastructure introduced in the delta.\n\
             - **Deferred-scope hygiene** (`deferred_scope`) — revision-ask items silently \
               dropped or deferred only in prose without an engine-recorded `propose deferred-scope` \
               declaration (manual/interactive verification a headless worker cannot perform \
               is exempt with a plain prose note).\n\
             - **Agent-isms** (`agent_isms`) — bare Boss work-item ids (`T<n>`/`P<n>`), \
               \"the operator\"/actor references, or lineage-narrating code comments added by \
               the delta.\n\
             - **Tests** (`tests`) — missing or weakened tests for behaviour changed by the \
               delta.\n\
             {MIRROR_TESTS_RUBRIC}\
             {KILL_SWITCH_RUBRIC}"
        ),
        (ReviewScope::DocsOnly, false) => "## Delta review rubric — docs-only PR\n\
             \n\
             This PR contains only documentation files. Apply the **light rubric** to the \
             delta and prior findings only — skip code-review concerns.\n\
             \n\
             - Confirm each prior finding is resolved or carry it forward.\n\
             - Check the delta for structure, completeness, internal consistency, and \
               required design-doc sections where applicable.\n\
             - Run the single **Whole-PR duplication check** over the **Changed files** list \
               to confirm no duplicate document copy was left behind.\n"
            .to_owned(),
    }
}

fn render_remediation_delta_rereviewer_prompt(
    brief: &ReviewBriefPacket,
    destination: &ReviewerReportDestination,
    scope: ReviewScope,
    ctx: Option<&PrReviewContext>,
    delta: &DeltaRereviewContext,
    pr_metadata_block: &str,
    repo_slug: &str,
) -> String {
    let brief_block = crate::brief::render_brief_packet_block(brief);
    let target_sha = destination.target_sha.as_str();
    let pr_url = destination.pr_url.as_str();
    let pr_ref = ctx
        .map(|c| c.pr_number.to_string())
        .or_else(|| pr_url.rsplit('/').next().filter(|s| !s.is_empty()).map(str::to_owned))
        .unwrap_or_else(|| pr_url.to_owned());
    let rem = delta
        .remediation_review
        .as_ref()
        .or_else(|| ctx.and_then(|c| c.remediation_review.as_ref()))
        .expect("remediation context checked by caller");
    let remediation_diff = delta.delta_diff_content.as_deref();
    let approved_sha = rem.approved_head_sha.as_str();
    let merged_parent_deletion_block = ctx
        .map(|c| render_merged_parent_deletion_block(&c.merged_parent_deletions))
        .unwrap_or_default();
    let supersession_flag_block = ctx
        .map(|c| crate::blocks::render_supersession_flag_block(&c.supersession_flags))
        .unwrap_or_default();
    let boss_construct_sweep_block = ctx
        .map(|c| crate::blocks::render_boss_construct_sweep_block(&c.boss_construct_refs))
        .unwrap_or_default();
    let verdict_submission_block =
        crate::blocks::render_verdict_submission_block(&destination.batch_id, &destination.body_path);
    let repo_rule_precedence = crate::blocks::REPO_RULE_PRECEDENCE_GUIDANCE;
    let rubric = render_remediation_rubric_section(&scope);

    let (diff_step, embedded_section) = render_remediation_diff_sections(remediation_diff, rem, &pr_ref, repo_slug);
    let (broken_main_block, broken_main_schema_tail) = match rem.broken_main_test_exception.as_ref() {
        Some(exc) => (
            render_broken_main_test_exception_block_for_role(exc, BrokenMainPromptRole::Verdict),
            ",\n  \"broken_main_test_fix_approved\": false",
        ),
        None => (String::new(), ""),
    };

    format!(
        "# Automatic merge-remediation diff review\n\
         \n\
         You are the sole reviewer for an automatic merge-flow remediation (conflict \
         resolution, rebase, or CI fix). A merge was already requested and approved at \
         commit `{approved_sha}`, and the automatic remediation pushed `{target_sha}`. \
         Your job is to review **only the remediation's own diff** — the change in this \
         PR's authored contribution between `{approved_sha}` and `{target_sha}`, \
         excluding changes brought in from the base branch — and submit a single \
         structured `SupervisorVerdict` JSON directly. {BASE_BRANCH_SCOPE_NOTE}\n\
         \n\
         You MUST NOT change the PR in any way: no commits, no pushes, no `gh` writes, no \
         edits to repo files or branches, no comments on GitHub. You operate **read-only** \
         on the PR. The ONE write you make is your verdict JSON body file and the single \
         local `\"$BOSS_BIN\" propose review-verdict` call below.\n\
         \n\
         ## `gh` requires `--repo` in this workspace\n\
         \n\
         This repo is `{repo_slug}`. `gh` cannot auto-detect the repo in a jj workspace \
         (there is no `.git` directory at the root — only `.jj/`). Pass `--repo {repo_slug}` \
         on every `gh` command (`gh pr view`, `gh pr diff`, `gh api`, etc.).\n\
         \n\
         ## PR under review\n\
         \n\
         {brief_block}\
         **PR:** {pr_url}\n\
         {pr_metadata_block}\n\
         ## Remediation-only review scope — HARD BOUNDARY\n\
         \n\
         1. **Review ONLY the remediation's own diff (`{approved_sha}` → `{target_sha}`, excluding base-branch changes).** \
            Do NOT re-review unchanged PR files or hunks that were already part of `{approved_sha}`. \
            Do NOT carry forward or re-raise prior-round findings outside the remediation diff. \
            {BASE_BRANCH_SCOPE_NOTE}\n\
         2. **Verify conflict/CI repair integrity.** Check that the remediation did not introduce \
            bugs, drop approved PR logic not superseded by the base branch, break invariants at the \
            reconciled hunks, or weaken tests.\n\
         \n\
         {merged_parent_deletion_block}\
         {broken_main_block}\
         {supersession_flag_block}\
         {boss_construct_sweep_block}\
         {repo_rule_precedence}\
         {required_changes_guidance}\
         ## Review steps\n\
         \n\
         1. Your workspace is already checked out to `{target_sha}` — read remediation-changed \
            files directly with `Read`, `cat`, `grep`, etc.\n\
         {diff_step}\
         3. Restrict every finding strictly to files and hunks modified by the remediation.\n\
         4. Submit your `SupervisorVerdict` JSON using **Required output** below.\n\
         \n\
         {embedded_section}\
         {rubric}\n\
         ## Scope gate\n\
         \n\
         {scope_gate_guidance}\n\
         {scope_disposition_guidance}\n\
         \n\
         ## `revision_warranted`\n\
         \n\
         Set to `true` when there is at least one finding **inside the remediation diff** at \
         `critical`/`high` severity, or any finding inside the remediation diff with \
         `category: \"regression\"`, `\"duplication\"`, `\"deferred_scope\"`, or `\"agent_isms\"`, \
         at medium severity or above. Set to `false` when the remediation diff is clean (or has \
         only `medium`/`low` non-gating observations).\n\
         \n\
         {verdict_submission_block}\
         \n\
         This is static analysis only. Do not run builds, tests, formatters, generators, or\n\
         executable code.\n\
         \n\
         Schema:\n\
         \n\
         ```jsonc\n\
         {{\n\
           \"batch_id\": \"{batch_id}\",\n\
           \"pr_url\": \"{pr_url}\",\n\
           \"target_sha\": \"{target_sha}\",\n\
           \"phase\": \"pre_merge\",\n\
           \"summary\": \"<concise assessment of the remediation diff>\",\n\
           \"revision_warranted\": false,\n\
           \"findings\": [\n\
             {{\n\
               \"id\": \"C1\",\n\
               \"severity\": \"critical | high | medium | low\",\n\
               \"category\": \"correctness | regression | architecture | readability | tests | edgecase | duplication | deferred_scope | agent_isms\",\n\
               \"confidence\": \"high | medium | low\",\n\
               \"file\": \"path/to/file.rs\",\n\
               \"location\": \"fn foo, ~L42\",\n\
               \"title\": \"<short scannable title>\",\n\
               \"detail\": \"<concrete description + what to change>\",\n\
               \"sources\": [\"claude\"]\n\
               // add \"required_changes\": [\"<change>\", \"<change>\"] only when the finding needs two or more changes\n\
             }}\n\
           ],\n\
           \"contradictions\": []{broken_main_schema_tail}\n\
         }}\n\
         ```\n\
         \n\
         `findings` may be empty when the remediation diff is clean. `contradictions` is always \
         `[]` here. Give every finding a unique `id` (`C1`, `C2`, ...); `sources` on every \
         finding must be exactly `[\"claude\"]`; omit `location` when it does not apply; omit \
         `rejected`.\n",
        approved_sha = approved_sha,
        target_sha = target_sha,
        repo_slug = repo_slug,
        brief_block = brief_block,
        pr_url = pr_url,
        pr_metadata_block = pr_metadata_block,
        merged_parent_deletion_block = merged_parent_deletion_block,
        supersession_flag_block = supersession_flag_block,
        boss_construct_sweep_block = boss_construct_sweep_block,
        repo_rule_precedence = repo_rule_precedence,
        required_changes_guidance = crate::blocks::REQUIRED_CHANGES_GUIDANCE,
        diff_step = diff_step,
        embedded_section = embedded_section,
        rubric = rubric,
        scope_gate_guidance = crate::scope_gate_prompt::SCOPE_GATE_GUIDANCE,
        scope_disposition_guidance = crate::scope_gate_prompt::SCOPE_DISPOSITION_GUIDANCE,
        verdict_submission_block = verdict_submission_block,
        batch_id = destination.batch_id,
    )
}

pub(crate) fn render_remediation_diff_sections(
    diff: Option<&str>,
    rem: &RemediationReviewContext,
    pr_ref: &str,
    repo_slug: &str,
) -> (String, String) {
    let approved_ref = rem
        .approved_hunks_reference
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|ref_block| {
            format!(
                "### Approved PR hunks replaced or omitted in repaired head\n\n\
                 For reference against `{}`:\n\n{ref_block}\n\n",
                rem.approved_head_sha
            )
        })
        .unwrap_or_default();

    if let Some(diff) = diff.filter(|d| !d.trim().is_empty()) {
        let step = "2. The remediation's own diff (excluding base-branch changes and untouched PR files) \
                    is pre-embedded in **Remediation diff** below — do NOT fetch or review the full PR diff.\n"
            .to_owned();
        let section = format!(
            "## Remediation diff (excluding base-branch changes)\n\n\
             Changes in this PR's authored contribution between `{}` and `{}` \
             (excluding unchanged PR hunks and base-branch updates). {BASE_BRANCH_SCOPE_NOTE}\n\n\
             ```diff\n{diff}\n```\n\n\
             {approved_ref}",
            rem.approved_head_sha, rem.target_sha
        );
        return (step, section);
    }

    if rem.diff_computed && rem.changed_files.is_empty() {
        let step = "2. Deterministic comparison found **zero authored PR changes** between the approved \
                    commit and the repaired commit outside base-branch updates and generated lockfiles.\n"
            .to_owned();
        let section = format!(
            "## Remediation diff (excluding base-branch changes)\n\n\
             No authored PR lines changed between `{}` and `{}` outside base-branch updates and \
             generated lockfile regenerations. Unless a merged-parent deletion block above names a \
             regression, report clean (`findings: []`, `revision_warranted: false`).\n\n\
             {approved_ref}",
            rem.approved_head_sha, rem.target_sha
        );
        return (step, section);
    }

    let files_clause = if rem.changed_files.is_empty() {
        String::new()
    } else {
        let list = rem
            .changed_files
            .iter()
            .map(|f| format!("`{f}`"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(" Restrict your inspection to remediation-changed files: {list}.")
    };
    let step = format!(
        "2. Compare the PR's authored changes at `{}` vs `{}` (each against its own merge base \
         via `gh pr view {pr_ref} --repo {repo_slug}` / `gh api repos/{repo_slug}/compare/<base>...<head>`), \
         excluding changes brought in by the base branch.{files_clause} {BASE_BRANCH_SCOPE_NOTE}\n",
        rem.approved_head_sha, rem.target_sha
    );
    (step, approved_ref)
}

fn render_remediation_rubric_section(scope: &ReviewScope) -> String {
    match scope {
        ReviewScope::Code => format!(
            "## Remediation diff rubric — code PR\n\
             \n\
             Apply a **high bar** strictly to the remediation diff: push back only on real \
             problems introduced by or inside the remediation, not stylistic preferences or \
             pre-existing PR code. {BASE_BRANCH_SCOPE_NOTE}\n\
             \n\
             Check the remediation diff for:\n\
             \n\
             - **Correctness and edge cases** (`correctness`, `edgecase`) — bugs, broken \
               invariants, mishandled errors, or races introduced by the conflict/CI fix.\n\
             - **Regressions and dropped PR logic** (`regression`) — approved PR changes or \
               merged-parent surfaces dropped by the remediation without base-branch supersession.\n\
             - **Duplication** (`duplication`) — duplicate definitions or left-behind copies \
               created while resolving a move/refactor conflict.\n\
             - **Agent-isms** (`agent_isms`) — bare Boss work-item ids (`T<n>`/`P<n>`), actor \
               references, or lineage-narrating comments added in the remediation diff.\n\
             - **Tests** (`tests`) — weakened, deleted, or newly ignored tests in the remediation.\n\
             {MIRROR_TESTS_RUBRIC}\
             {KILL_SWITCH_RUBRIC}"
        ),
        ReviewScope::DocsOnly => format!(
            "## Remediation diff rubric — docs-only PR\n\
             \n\
             Apply the **light rubric** strictly to the remediation diff — skip code-review \
             concerns and untouched sections. {BASE_BRANCH_SCOPE_NOTE}\n\
             \n\
             - Confirm the remediation did not drop approved content or corrupt markdown structure.\n"
        ),
    }
}

/// Render exception verification for a full-PR leaf review without changing
/// its review scope.
pub(crate) fn render_unscoped_exception_block(ctx: Option<&PrReviewContext>) -> String {
    ctx.filter(|c| c.remediation_review.is_none())
        .and_then(|c| c.broken_main_test_exception.as_ref())
        .map(|exc| render_broken_main_test_exception_block_for_role(exc, BrokenMainPromptRole::Leaf))
        .unwrap_or_default()
}

/// Scope block injected into batch leaf / legacy reviewer prompts when reviewing
/// an automatic merge-flow remediation head while a merge request stands.
pub fn render_batch_remediation_scope_block(rem: &RemediationReviewContext, diff_embedded: bool) -> String {
    let availability = if diff_embedded {
        "The embedded diff and file list are scoped to this remediation diff."
    } else if rem.diff_computed && rem.changed_files.is_empty() {
        "Deterministic comparison found zero authored PR changes outside base-branch updates and generated lockfiles (see Review step 2 below)."
    } else {
        "Follow Review step 2 below to compare the PR's authored changes (each against its own merge base)."
    };
    let files_note = if rem.diff_computed && rem.changed_files.is_empty() {
        "No authored PR files changed outside base-branch updates and generated lockfile regenerations.\n\n".to_owned()
    } else if !rem.changed_files.is_empty() {
        let list = rem
            .changed_files
            .iter()
            .map(|f| format!("- `{f}`"))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "**Remediation-changed files ({}):**\n{list}\n\n",
            rem.changed_files.len()
        )
    } else {
        String::new()
    };
    let broken_main_block = rem
        .broken_main_test_exception
        .as_ref()
        .map(|exc| render_broken_main_test_exception_block_for_role(exc, BrokenMainPromptRole::Leaf))
        .unwrap_or_default();
    format!(
        "## Automatic merge-remediation diff scope — HARD BOUNDARY\n\
         \n\
         A merge was already requested and approved at commit `{approved}`. An automatic \
         merge-flow remediation (conflict resolution, rebase, or CI fix) pushed `{target}`.\n\
         \n\
         - **Review ONLY the remediation's own diff** between `{approved}` and `{target}` \
           (excluding changes brought in from the base branch). {availability}\n\
         - **Do NOT review or raise findings on untouched PR files or hunks** from `{approved}`, \
           and do NOT re-raise prior-round findings outside the remediation diff.\n\
         - {BASE_BRANCH_SCOPE_NOTE}\n\
         \n\
         {files_note}{broken_main_block}",
        approved = rem.approved_head_sha,
        target = rem.target_sha,
    )
}

/// Scope block injected into the batch supervisor consolidation prompt when
/// consolidating leaf reports for an automatic merge-flow remediation head.
pub fn render_supervisor_remediation_scope_block(rem: &RemediationReviewContext) -> String {
    let files_note = if rem.diff_computed && rem.changed_files.is_empty() {
        "Deterministic comparison found **no authored PR file changes** outside base-branch updates \
         and generated lockfiles. Valid leaf findings outside that diff must still be retained.\n\n"
            .to_owned()
    } else if !rem.changed_files.is_empty() {
        let list = rem
            .changed_files
            .iter()
            .map(|f| format!("`{f}`"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("**Remediation-changed files:** {list}\n\n")
    } else {
        String::new()
    };
    let broken_main_block = rem
        .broken_main_test_exception
        .as_ref()
        .map(|exc| render_broken_main_test_exception_block_for_role(exc, BrokenMainPromptRole::Verdict))
        .unwrap_or_default();
    format!(
        "## Automatic merge-remediation consolidation scope — HARD BOUNDARY\n\
         \n\
         A merge was already requested at commit `{approved}` before an automatic remediation \
         (conflict resolution, rebase, or CI fix) pushed `{target}`. Keep every valid leaf finding \
         in `findings` regardless of location, including untouched PR and base-branch code. \
         Do not reject a finding because it is outside the remediation diff. The engine decides \
         which findings block this merge and surfaces out-of-diff findings separately. {files_note}{broken_main_block}",
        approved = rem.approved_head_sha,
        target = rem.target_sha,
    )
}

/// Which output schema the reader of a broken-main test-fix exception block submits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokenMainPromptRole {
    /// Leaf reviewer submitting `ReviewerReport` (which uses
    /// `deny_unknown_fields` and has no `broken_main_test_fix_approved` field).
    Leaf,
    /// Consolidating supervisor or sole remediation reviewer submitting
    /// `SupervisorVerdict`.
    Verdict,
}

/// Render the mandatory broken-main test-fix exception checklist with
/// role-specific output instructions so leaf reviewers are never told to add a
/// field rejected by `ReviewerReport`.
pub fn render_broken_main_test_exception_block_for_role(
    exc: &crate::types::BrokenMainTestExceptionContext,
    role: BrokenMainPromptRole,
) -> String {
    let tests = exc
        .tests
        .iter()
        .map(|t| format!("- `{t}`"))
        .collect::<Vec<_>>()
        .join("\n");
    let files = exc
        .out_of_scope_files
        .iter()
        .map(|f| format!("- `{f}`"))
        .collect::<Vec<_>>()
        .join("\n");
    let evidence = exc
        .evidence
        .iter()
        .map(|e| format!("- {e}"))
        .collect::<Vec<_>>()
        .join("\n");
    let output_instruction = match role {
        BrokenMainPromptRole::Leaf => {
            "In your `ReviewerReport` JSON, do **not** add `broken_main_test_fix_approved` (the \
             leaf report schema rejects unknown fields). Instead, state the pass/fail result for \
             each criterion (1–4) and every out-of-scope file in `summary`. If **any** criterion \
             fails or cannot be established, raise a `high` finding in `findings` naming the exact \
             file and failing criterion."
        }
        BrokenMainPromptRole::Verdict => {
            "In your `SupervisorVerdict` JSON, set `\"broken_main_test_fix_approved\": true` \
             **only** if every criterion above is positively confirmed and there are zero blocking \
             findings. If **any** criterion fails or cannot be established, set \
             `\"broken_main_test_fix_approved\": false` and report a `high` finding naming the \
             exact file and failing criterion."
        }
    };
    format!(
        "## Broken-main test-fix exception check — REQUIRED\n\
         \n\
         This automatic repair touched files outside the approved PR's original scope. The merge \
         request may stay active **only** if every out-of-scope change strictly fixes the named \
         broken-main test target(s) below.\n\
         \n\
         **Named failing test target(s):**\n{tests}\n\
         \n\
         **Engine-recorded broken-main evidence:**\n{evidence}\n\
         \n\
         **Out-of-scope file(s) under review:**\n{files}\n\
         \n\
         Verify **all** of these for every out-of-scope file above:\n\
         1. Every out-of-scope change serves only to fix the named test target(s). Even one \
            unrelated edit disqualifies the exception.\n\
         2. The fix does **not** weaken the test: no deleting, skipping, or ignoring it \
            (`#[ignore]`, `xfail`, `.skip`, early return), no loosened assertions, and no raised \
            timeouts just to hide the failure.\n\
         3. Test support code may change when strictly needed for that test fix.\n\
         4. **No** change to product behaviour in the out-of-scope files.\n\
         \n\
         {output_instruction}\n\n"
    )
}

/// What happened to the findings in parts of the PR that the automatic fix didn't change.
#[derive(Debug, Clone, Copy)]
pub struct OutOfRemediationDisposition {
    /// A standalone follow-up work item carries the ordinary findings.
    pub followup_created: bool,
    /// The scope-expanding findings are held for an owner decision.
    pub held_for_scope_decision: bool,
    /// Findings inside the remediation diff block the merge request.
    pub in_diff_blocking: bool,
}

/// Render the PR comment surfacing findings raised in parts of the PR that the
/// automatic fix didn't change while an owner's merge request was active.
pub fn render_out_of_remediation_diff_comment(
    findings: &[&ReviewFinding],
    approved_head: &str,
    head_sha: &str,
    disposition: OutOfRemediationDisposition,
) -> String {
    let reviewed = crate::render::format_reviewed_sha_suffix(head_sha);
    let approved_note = if approved_head.is_empty() {
        String::new()
    } else {
        format!(" (approved at `{approved_head}`)")
    };
    let effect_note = if disposition.in_diff_blocking {
        "they are not what is blocking the merge request. Findings inside the remediation's own diff are handled separately."
    } else {
        "they did not cancel or block the merge request."
    };
    let followup_note = if disposition.followup_created {
        " A standalone follow-up work item was created to address them after this PR lands."
    } else {
        ""
    };
    let decision_note = if disposition.held_for_scope_decision {
        " Findings that would expand the PR's scope are not part of any follow-up; they are held for an owner scope decision."
    } else {
        ""
    };
    let mut out = format!(
        "Automated review{reviewed} noted {} finding(s) in parts of the PR that the automatic fix didn't change \
         while a merge request{approved_note} was active. Because they are in parts of the PR that the \
         automatic fix didn't change, {effect_note}{followup_note}{decision_note}\n\n",
        findings.len()
    );
    for f in findings {
        out.push_str(&crate::render::format_comment_finding_bullet(f, true));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::render_reviewer_initial_prompt;

    fn sample_destination() -> ReviewerReportDestination {
        ReviewerReportDestination::builder()
            .batch_id("rvb_delta_1")
            .pr_url("https://github.com/org/repo/pull/42")
            .target_sha("head-sha-2")
            .phase(boss_protocol::ReviewBatchPhase::PreMerge)
            .body_path("/tmp/boss-worker-output/exec_delta_1.review-result.json")
            .build()
    }

    fn sample_ctx() -> PrReviewContext {
        PrReviewContext::builder()
            .pr_number(42)
            .base_sha("base-sha-0")
            .head_sha("head-sha-2")
            .changed_files(vec![
                "tools/boss/engine/pr-review/src/delta_render.rs".to_owned(),
                "tools/boss/engine/completion/src/pr_transition.rs".to_owned(),
            ])
            .last_reviewed_sha("head-sha-1")
            .build()
    }

    fn sample_prior_round() -> PriorReviewRound {
        PriorReviewRound::builder()
            .head_sha("head-sha-1")
            .summary("Round 1 found a missing stale-head check.")
            .findings(vec![
                PriorReviewFinding::builder()
                    .id("C1")
                    .severity(ReviewFindingSeverity::High)
                    .category(ReviewFindingCategory::Correctness)
                    .file("tools/boss/engine/completion/src/pr_transition.rs")
                    .location("finalize_pr_transition, ~L435")
                    .title("Missing stale-head check on repeat review")
                    .detail("Verify the head SHA before minting a revision.")
                    .build(),
            ])
            .build()
    }

    #[test]
    fn repeat_code_prompts_contain_mirror_test_guidance() {
        for history_rewritten in [false, true] {
            let delta = DeltaRereviewContext::builder()
                .history_rewritten(history_rewritten)
                .build();
            let prompt = render_delta_rereviewer_initial_prompt(
                &ReviewBriefPacket::from_task("Add a feature", "Implement the feature."),
                &sample_destination(),
                ReviewScope::Code,
                Some(&sample_ctx()),
                &delta,
                "org/repo",
            );
            assert!(prompt.contains("**Mirror tests**"), "{prompt}");
            assert!(
                prompt.contains("the expected set must be derived from the same source"),
                "{prompt}"
            );
        }
    }

    #[test]
    fn delta_prompt_carries_prior_findings_delta_diff_changed_files_and_duplication_check() {
        let brief = ReviewBriefPacket::from_task("Address review findings", "Fix C1 from round 1.");
        let delta = DeltaRereviewContext::builder()
            .prior_round(sample_prior_round())
            .delta_diff_content("diff --git a/src/a.rs b/src/a.rs\n+check_stale_head();\n")
            .build();
        let prompt = render_delta_rereviewer_initial_prompt(
            &brief,
            &sample_destination(),
            ReviewScope::Code,
            Some(&sample_ctx()),
            &delta,
            "org/repo",
        );

        // Prior findings & resolution requirement.
        assert!(prompt.contains("## Prior round findings"), "{prompt}");
        assert!(prompt.contains("`C1` [high] Missing stale-head check on repeat review"));
        assert!(prompt.contains("Verify the head SHA before minting a revision."));
        assert!(prompt.contains("Mark each finding below **resolved** or **unresolved**"));

        // Delta diff embedded & delta-only framing replacing whole-PR wording.
        assert!(prompt.contains("## Delta diff"), "{prompt}");
        assert!(prompt.contains("+check_stale_head();"));
        assert!(prompt.contains("review **only the delta** since `head-sha-1`"));
        assert!(
            !prompt.contains("Do not scope your review to a diff-only view"),
            "delta brief must replace the broad non-diff-only wording"
        );

        // Changed-file list and explicit whole-PR duplication check.
        assert!(prompt.contains("**Changed files (2):**"));
        assert!(prompt.contains("- `tools/boss/engine/pr-review/src/delta_render.rs`"));
        assert!(prompt.contains("- `tools/boss/engine/completion/src/pr_transition.rs`"));
        assert!(prompt.contains("Whole-PR duplication check — REQUIRED"));
        assert!(prompt.contains("left duplicate copies"));

        assert!(
            prompt.contains("the repo rule wins"),
            "delta prompt must state repo-rule precedence:\n{prompt}"
        );
        assert!(
            prompt.contains("Screenshot evidence lives in Boss attachments"),
            "delta prompt must state the attach-only screenshot rule:\n{prompt}"
        );

        // Solo pre-merge verdict submission contract.
        assert!(prompt.contains("\"$BOSS_BIN\" propose review-verdict --batch-id rvb_delta_1"));
        assert!(prompt.contains("\"phase\": \"pre_merge\""));
        assert!(prompt.contains("\"sources\": [\"claude\"]"));
        assert!(prompt.contains("\"contradictions\": []"));
        assert!(prompt.contains("omit `rejected`"));

        // Prompt must never reveal experiment machinery.
        let lower = prompt.to_ascii_lowercase();
        for forbidden in ["experiment", "treatment", "control arm", "delta_rereview", "a/b"] {
            assert!(
                !lower.contains(forbidden),
                "delta brief must not leak experiment term `{forbidden}`"
            );
        }
    }

    #[test]
    fn delta_prompt_falls_back_to_compare_command_when_delta_diff_not_embedded() {
        let brief = ReviewBriefPacket::from_task("Address review findings", "Fix C1.");
        let delta = DeltaRereviewContext::builder()
            .prior_round(sample_prior_round())
            .build();
        let prompt = render_delta_rereviewer_initial_prompt(
            &brief,
            &sample_destination(),
            ReviewScope::Code,
            Some(&sample_ctx()),
            &delta,
            "org/repo",
        );

        assert!(!prompt.contains("## Delta diff"));
        assert!(
            prompt.contains(
                "gh api repos/org/repo/compare/head-sha-1...head-sha-2 -H \"Accept: application/vnd.github.diff\""
            ),
            "expected compare command fallback:\n{prompt}"
        );
        assert!(prompt.contains("is still an ancestor of `head-sha-2`"), "{prompt}");
    }

    #[test]
    fn delta_prompt_handles_clean_legacy_and_missing_prior_rounds() {
        let brief = ReviewBriefPacket::from_task("Fix CI", "Make tests green.");
        let dest = sample_destination();
        let ctx = sample_ctx();

        let clean = DeltaRereviewContext::builder()
            .prior_round(PriorReviewRound::builder().head_sha("head-sha-1").build())
            .build();
        let clean_prompt =
            render_delta_rereviewer_initial_prompt(&brief, &dest, ReviewScope::Code, Some(&ctx), &clean, "org/repo");
        assert!(clean_prompt.contains("recorded no findings (clean pass)"));

        let legacy = DeltaRereviewContext::builder()
            .prior_round(
                PriorReviewRound::builder()
                    .head_sha("head-sha-1")
                    .legacy_revision_instructions("### [high] Old bug\nFix foo.")
                    .build(),
            )
            .build();
        let legacy_prompt =
            render_delta_rereviewer_initial_prompt(&brief, &dest, ReviewScope::Code, Some(&ctx), &legacy, "org/repo");
        assert!(legacy_prompt.contains("### [high] Old bug"));

        let missing = DeltaRereviewContext::default();
        let missing_prompt = render_delta_rereviewer_initial_prompt(
            &brief,
            &dest,
            ReviewScope::DocsOnly,
            Some(&ctx),
            &missing,
            "org/repo",
        );
        assert!(missing_prompt.contains("No prior-round findings are recorded"));
        assert!(missing_prompt.contains("## Delta review rubric — docs-only PR"));
    }

    #[test]
    fn control_revision_prompt_keeps_original_non_diff_only_wording() {
        let brief = ReviewBriefPacket::from_task("Address review findings", "Fix C1.");
        let control = render_reviewer_initial_prompt(
            &brief,
            "https://github.com/org/repo/pull/42",
            "/tmp/out.json",
            ReviewScope::Code,
            Some(&sample_ctx()),
            "org/repo",
        );
        assert!(
            control.contains("Do not scope your review to a diff-only view"),
            "control/first-round prompt must remain unchanged"
        );
    }

    fn render_with(delta: &DeltaRereviewContext) -> String {
        render_delta_rereviewer_initial_prompt(
            &ReviewBriefPacket::from_task("Address review findings", "Fix C1 from round 1."),
            &sample_destination(),
            ReviewScope::Code,
            Some(&sample_ctx()),
            delta,
            "org/repo",
        )
    }

    #[test]
    fn delta_prompt_carries_scope_gate_guidance_and_schema_fields() {
        let prompt = render_with(
            &DeltaRereviewContext::builder()
                .prior_round(sample_prior_round())
                .build(),
        );
        assert!(prompt.contains("**Scope gate.**"));
        assert!(prompt.contains("scope_reason: \"A+C\""));
        assert!(prompt.contains("still awaiting a decision"));
        assert!(prompt.contains("held for a scope decision are not listed above"));
        assert!(prompt.contains("**Required resolution.**"));
        assert!(prompt.contains("`required_resolution`: \"scope_disposition\""));
    }

    fn assert_no_delta_only_restrictions(prompt: &str) {
        for forbidden in [
            "# Delta PR re-review",
            "review **only the delta**",
            "## Delta-only review scope",
            "Review only the delta",
            "Do not re-review unchanged parts",
            "scoped strictly to the delta",
            "## Delta review rubric",
            "Check the delta for:",
            "Focus on the delta",
            "Review the delta since",
        ] {
            assert!(
                !prompt.contains(forbidden),
                "rewritten-history prompt must not contain delta-only restriction {forbidden:?}:\n{prompt}"
            );
        }
    }

    #[test]
    fn rebased_or_amended_history_reviews_the_full_pr_diff_instead_of_a_delta() {
        let prompt = render_with(
            &DeltaRereviewContext::builder()
                .prior_round(sample_prior_round())
                .delta_diff_content("diff --git a/src/a.rs b/src/a.rs\n+whole_pr_change();\n")
                .history_rewritten(true)
                .build(),
        );
        assert!(
            prompt.contains("# PR re-review (history rewritten — full PR diff)"),
            "{prompt}"
        );
        assert!(
            prompt.contains("## Full-PR re-review scope (history rewritten)"),
            "{prompt}"
        );
        assert!(prompt.contains("## Full-PR re-review rubric — code PR"), "{prompt}");
        assert!(prompt.contains("## Full PR diff (history rewritten)"), "{prompt}");
        assert!(prompt.contains("+whole_pr_change();"));
        assert!(prompt.contains("Whole-PR duplication check — REQUIRED"));
        assert!(!prompt.contains("## Delta diff"));
        assert!(prompt.contains("out of scope: do not raise findings against upstream code"));
        assert_no_delta_only_restrictions(&prompt);
    }

    #[test]
    fn rewritten_history_without_an_embedded_diff_never_points_at_a_compare_range() {
        let prompt = render_with(
            &DeltaRereviewContext::builder()
                .prior_round(sample_prior_round())
                .history_rewritten(true)
                .build(),
        );
        assert!(prompt.contains("gh pr diff 42 --repo org/repo"), "{prompt}");
        assert!(!prompt.contains("compare/head-sha-1...head-sha-2"), "{prompt}");
        assert!(prompt.contains("do NOT diff against the last reviewed commit"));
        assert_no_delta_only_restrictions(&prompt);

        // Also check docs-only and missing-prior-round fallback text under rewritten history.
        let docs_prompt = render_delta_rereviewer_initial_prompt(
            &ReviewBriefPacket::from_task("Update docs", "Fix section 2."),
            &sample_destination(),
            ReviewScope::DocsOnly,
            Some(&sample_ctx()),
            &DeltaRereviewContext::builder().history_rewritten(true).build(),
            "org/repo",
        );
        assert!(docs_prompt.contains("## Full-PR re-review rubric — docs-only PR"));
        assert_no_delta_only_restrictions(&docs_prompt);
    }

    #[test]
    fn a_linear_delta_tells_the_reviewer_base_branch_changes_are_out_of_scope() {
        let prompt = render_with(
            &DeltaRereviewContext::builder()
                .prior_round(sample_prior_round())
                .delta_diff_content("diff --git a/src/a.rs b/src/a.rs\n+x();\n")
                .build(),
        );
        assert!(prompt.contains("## Delta diff"));
        assert!(prompt.contains("came in from the base branch"));
    }

    #[test]
    fn delta_and_full_code_rubrics_include_runtime_kill_switch_rule() {
        let delta_prompt = render_with(
            &DeltaRereviewContext::builder()
                .prior_round(sample_prior_round())
                .delta_diff_content("diff --git a/src/a.rs b/src/a.rs\n+x();\n")
                .build(),
        );
        assert!(delta_prompt.contains("Runtime kill switches"));
        assert!(
            delta_prompt
                .contains("applies only to changes to the Boss engine that could break or degrade Boss in production")
        );
        assert!(
            !delta_prompt.contains("(`category: \"tests\"`)\n\n- **Runtime kill switches**"),
            "delta rubric should not insert a blank line between mirror-tests and kill-switch bullets"
        );

        let full_prompt = render_with(&DeltaRereviewContext::builder().history_rewritten(true).build());
        assert!(full_prompt.contains("Runtime kill switches"));
        assert!(
            full_prompt
                .contains("applies only to changes to the Boss engine that could break or degrade Boss in production")
        );
        assert!(
            !full_prompt.contains("(`category: \"tests\"`)\n\n- **Runtime kill switches**"),
            "full-PR rubric should not insert a blank line between mirror-tests and kill-switch bullets"
        );
    }
}

#[cfg(test)]
mod remediation_scope_tests {
    use super::*;

    #[test]
    fn consolidation_preserves_valid_out_of_diff_leaf_findings_even_for_empty_diff() {
        let rem = RemediationReviewContext::builder()
            .approved_head_sha("approved")
            .target_sha("repaired")
            .diff_computed(true)
            .build();
        let prompt = render_supervisor_remediation_scope_block(&rem);
        assert!(prompt.contains("Keep every valid leaf finding"));
        assert!(prompt.contains("including untouched PR and base-branch code"));
        assert!(prompt.contains("engine decides"));
        assert!(!prompt.contains("Reject any leaf finding"));
    }

    #[test]
    fn batch_diff_instructions_distinguish_embedded_empty_and_unavailable() {
        let mut rem = RemediationReviewContext::builder()
            .approved_head_sha("approved")
            .target_sha("repaired")
            .approved_hunks_reference("@@ -10,2 +10,3 @@\n+approved_only();")
            .diff_computed(true)
            .build();
        let empty = render_batch_remediation_scope_block(&rem, false);
        assert!(empty.contains("zero authored PR changes"));
        assert!(!empty.contains("embedded diff and file list are scoped"));
        assert!(!empty.contains("<PR>"));
        assert!(!empty.contains("<owner/repo>"));
        assert!(!empty.contains("2. "));
        rem.diff_computed = false;
        let unavailable = render_batch_remediation_scope_block(&rem, false);
        assert!(unavailable.contains("Review step 2"));
        assert!(!unavailable.contains("embedded diff and file list are scoped"));
        assert!(!unavailable.contains("<PR>"));
        assert!(!unavailable.contains("<owner/repo>"));
        assert!(!unavailable.contains("2. "));
        rem.changed_files.push("src/fix.rs".into());
        assert!(render_batch_remediation_scope_block(&rem, true).contains("embedded diff and file list are scoped"));

        // Full batch prompt renders the real repo/PR in Review step 2 and emits approved_hunks_reference once.
        let ctx = PrReviewContext::builder()
            .pr_number(42)
            .base_sha("base-sha")
            .head_sha("repaired")
            .changed_files(vec!["src/fix.rs".into()])
            .remediation_review(rem)
            .build();
        let full_prompt = crate::render::render_reviewer_initial_prompt(
            &ReviewBriefPacket::from_task("Fix conflict", "Resolve conflict."),
            "https://github.com/org/repo/pull/42",
            "/tmp/out.json",
            ReviewScope::Code,
            Some(&ctx),
            "org/repo",
        );
        assert!(!full_prompt.contains("<PR>"), "{full_prompt}");
        assert!(!full_prompt.contains("<owner/repo>"), "{full_prompt}");
        assert!(full_prompt.contains("gh pr view 42 --repo org/repo"), "{full_prompt}");
        assert_eq!(
            full_prompt
                .matches("### Approved PR hunks replaced or omitted in repaired head")
                .count(),
            1,
            "approved_hunks_reference must be rendered once:\n{full_prompt}"
        );
    }

    #[test]
    fn broken_main_test_exception_renders_into_remediation_prompts() {
        let exc = crate::types::BrokenMainTestExceptionContext::builder()
            .tests(vec!["//tools/boss/engine/driver-quota:driver-quota_test".to_owned()])
            .out_of_scope_files(vec!["tools/boss/engine/driver-quota/src/lib.rs".to_owned()])
            .evidence(vec!["failed on main build `eeee555`".to_owned()])
            .build();
        let rem = RemediationReviewContext::builder()
            .approved_head_sha("aaaa1111")
            .target_sha("bbbb2222")
            .changed_files(vec!["tools/boss/engine/driver-quota/src/lib.rs".to_owned()])
            .diff_computed(true)
            .broken_main_test_exception(exc)
            .build();
        let block = render_batch_remediation_scope_block(&rem, true);
        assert!(block.contains("//tools/boss/engine/driver-quota:driver-quota_test"));
        assert!(block.contains("tools/boss/engine/driver-quota/src/lib.rs"));
        assert!(block.contains("failed on main build `eeee555`"));
        assert!(block.contains("product behaviour"));
        // Leaf prompt must match ReviewerReport (deny_unknown_fields): tell the
        // leaf NOT to add broken_main_test_fix_approved and to report in summary.
        assert!(block.contains("ReviewerReport"));
        assert!(block.contains("do **not** add `broken_main_test_fix_approved`"));
        assert!(block.contains("summary"));
        assert!(!block.contains("SupervisorVerdict"));

        // Supervisor prompt submits SupervisorVerdict and must ask for the flag.
        let sup_block = render_supervisor_remediation_scope_block(&rem);
        assert!(sup_block.contains("Broken-main test-fix exception check"));
        assert!(sup_block.contains("SupervisorVerdict"));
        assert!(sup_block.contains("broken_main_test_fix_approved"));
        assert!(!sup_block.contains("do **not** add `broken_main_test_fix_approved`"));
    }
}
