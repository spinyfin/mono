//! Prompt and rubric rendering for the reviewer worker: the CLAUDE.md, the
//! initial task prompt, the scope-specific rubric, and the revision
//! instructions rendered from a [`ReviewResult`].

use crate::brief::ReviewBriefPacket;
use crate::parsing::AlwaysOnCategoryBar;
use crate::types::*;

/// Sentence instructing the worker to address every finding before the
/// revision it's mining closes out. The single source of truth for this
/// exact wording — `boss-engine-core`'s `review_findings_followup.rs`
/// rewrites it (via [`str::replace`]) into
/// `REVIEW_FINDINGS_FOLLOWUP_CLOSE_SENTENCE` when a merged/closed origin
/// converts a revision into a standalone follow-up, so a wording change here
/// cannot silently desync the two call sites. `boss-engine-core` already
/// depends on `boss-pr-review`, so importing this constant from there keeps
/// the dependency edge one-directional.
pub const REVISION_CLOSE_SENTENCE: &str = "Address ALL findings before finalising this revision.";

/// Heading text (without the `## ` marker) of the standing no-punting
/// boilerplate section `render_revision_instructions` emits ahead of the
/// findings. It is the structural marker the macOS app's document viewer
/// keys on to collapse that section by default — for every description
/// shape that carries it (a pre-merge revision brief and a post-merge
/// follow-up with its provenance preamble alike), regardless of the work
/// item's kind. Must stay byte-for-byte identical to
/// `RevisionBriefCollapsibleHeadings.hardRule` in
/// `tools/boss/app-macos/Sources/MarkdownDocumentChrome.swift`.
pub const REVISION_HARD_RULE_HEADING: &str = "HARD RULE: no punting — do the actual work";

/// Provenance of the PR that produced a `ReviewResult`. Threaded into both
/// the rendered revision instructions and the revision/follow-up card title so
/// a row is never anonymous — including after
/// `block_pending_revisions_on_parent_close` converts it from `revision` to
/// `followup` when the reviewed PR merges before the findings are addressed.
/// Only the public PR number is carried: both strings are worker-facing.
#[derive(Debug, Clone, Copy)]
pub struct ReviewOrigin {
    /// GitHub PR number parsed from `ReviewResult::pr_url`. `None` when the
    /// URL didn't parse to a canonical `.../pull/<n>` form (defensive; the
    /// finalize path always supplies a validated PR url in practice).
    pub pr_number: Option<i64>,
}

/// Engine-owned identity for a batch reviewer submission.
///
/// The leaf repeats these immutable fields in its JSON body. The engine still
/// derives the execution and member identity from the authenticated socket
/// peer when it accepts the proposal.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct ReviewerReportDestination {
    pub batch_id: String,
    pub pr_url: String,
    pub target_sha: String,
    pub phase: boss_protocol::ReviewBatchPhase,
    pub body_path: String,
}

impl ReviewOrigin {
    /// Public PR reference for worker-facing revision instructions.
    pub(crate) fn describe(&self) -> String {
        match self.pr_number {
            Some(pr) => format!("PR #{pr}"),
            None => "the reviewed PR".to_owned(),
        }
    }
}

/// Short (1–10 word) card title identifying the origin PR so
/// automated-review cards are distinguishable on the board without opening
/// them — see `boss task create-revision`'s `name` field.
pub fn render_revision_title(origin: ReviewOrigin, finding_count: usize) -> String {
    match origin.pr_number {
        Some(pr) => format!("PR #{pr} review: {finding_count} finding(s)"),
        None => format!("Automated PR review: {finding_count} finding(s)"),
    }
}

/// Work-item title for a follow-up minted from a **post-merge** review
/// batch (see `boss-engine-core`'s `merge_poller/post_merge_review.rs`). The
/// `"Post-merge review findings: "` prefix over [`render_revision_title`]'s
/// base form is deliberate — it is the only signal in the Boss kanban/list
/// views that distinguishes this follow-up from an ordinary pre-merge
/// findings revision, since a post-merge follow-up is never converted from a
/// live revision and always starts life as a standalone `followup`/`chore`.
pub fn render_post_merge_followup_title(origin: ReviewOrigin, finding_count: usize) -> String {
    format!(
        "Post-merge review findings: {}",
        render_revision_title(origin, finding_count)
    )
}

/// Provenance statement prepended to a post-merge-review follow-up's
/// description (the work-item description a worker receives as its task
/// instructions). States plainly, in engine-authored text rather than
/// leaving it to the worker to remember, that these findings came from a
/// post-merge review of `origin_pr_url` — and instructs the worker to carry
/// that same statement, with the same link, into the PR description it
/// opens for this follow-up. `origin_pr_url` must be a GitHub URL (never a
/// Boss work-item id): the follow-up PR text is checked by
/// `boss-ism/pr-text-leakage`, which forbids `T<n>`/`P<n>` shapes.
pub fn render_post_merge_followup_provenance(origin_pr_url: &str) -> String {
    format!(
        "**Provenance:** these findings were found in post-merge review of {origin_pr_url}.\n\
         \n\
         The PR description you open for this follow-up MUST state explicitly that these \
         findings were identified during a post-merge review of {origin_pr_url}, with a link \
         to that PR, so a reader of the follow-up PR can tell where it came from. For example: \
         \"Found in post-merge review of {origin_pr_url}.\"\n\
         \n"
    )
}

/// Title for findings discovered outside an automatic remediation's diff.
pub fn render_out_of_remediation_followup_title(origin: ReviewOrigin, finding_count: usize) -> String {
    let source = match origin.pr_number {
        Some(pr) => format!("PR #{pr}'s review"),
        None => "the review".to_owned(),
    };
    let findings = match finding_count {
        1 => "1 finding".to_owned(),
        count => format!("{count} findings"),
    };
    format!("Follow-up from {source}: {findings} that didn't block the merge")
}

/// Preserve pre-merge provenance without claiming that the source PR already merged.
pub fn render_out_of_remediation_followup_provenance(pr_url: &str) -> String {
    format!(
        "**Provenance:** these findings were identified during pre-merge review of {pr_url}, after the owner \
         asked to merge and Boss automatically fixed a conflict or failing CI. The review of that fix found \
         these problems in parts of the PR the fix had not changed. They did not hold up the merge, so they \
         became this separate follow-up.\n\
         \n\
         The follow-up PR description MUST state where these findings came from and link to {pr_url}.\n\
         \n"
    )
}

/// Render qualifying `ReviewResult` findings as human-readable revision
/// instructions.
///
/// Groups all findings by severity (critical first, low last) and formats
/// each with its title, file, location, and concrete detail. The rendering
/// is the `revision_instructions` passed to the revising worker — it must
/// be specific enough to act on without guessing.
///
/// Opens with `origin` (the PR reviewed) before the generic no-punting preamble, so the description alone
/// identifies what the findings are about.
///
/// This string is stored verbatim (only `.trim()`'d) as the created
/// revision's `description` and is what a worker actually reads: it is
/// interpolated unmodified into the revision's prompt (see
/// `compose_execution_prompt` / `compose_revision_directive` in
/// `tools/boss/engine/core/src/runner/prompt.rs`). Nothing about the text
/// itself may change presentationally without changing what the worker
/// receives — the macOS app's document viewer instead collapses the
/// `## HARD RULE: no punting — do the actual work` section by default
/// purely in its own rendering, keyed on that heading line being present in
/// the description (`REVISION_HARD_RULE_HEADING`; see
/// `RevisionBriefCollapsibleHeadings.hardRule` in
/// `tools/boss/app-macos/Sources/MarkdownDocumentChrome.swift`). The app
/// detects the heading structurally rather than by work-item kind or by
/// the surrounding prose, so a post-merge follow-up — whose description
/// prepends `render_post_merge_followup_provenance` to this rendering and
/// is a `followup`, not a `revision` — collapses the same way. If the
/// heading's wording ever changes, that Swift constant must change with it
/// or the collapse silently stops applying — it does not affect what a
/// worker reads either way.
pub fn render_revision_instructions(result: &ReviewResult, origin: ReviewOrigin) -> String {
    let mut out = format!(
        "Automated PR review of {} found {} finding(s) requiring attention.\n\
         {REVISION_CLOSE_SENTENCE}\n\
         \n\
         ## {REVISION_HARD_RULE_HEADING}\n\
         \n\
         Each finding below requires a real code change that resolves it.\n\
         The following are FORBIDDEN — they do NOT count as addressing a finding:\n\
         \n\
         - Filing a follow-up task or issue in lieu of fixing the finding.\n\
         - Leaving a `TODO`, `FIXME`, `Phase N`, \"wire this later\", or similar\n\
           deferral comment and calling the finding done.\n\
         - Acknowledging the finding in a comment or PR description without making\n\
           the substantive code change it requires.\n\
         - Marking the revision complete while a finding's core work is unaddressed.\n\
         \n\
         For example: a \"write-only field\" finding requires wiring the READ/consumer\n\
         side so the field is actually used — not a TODO comment promising to do so\n\
         later, and not a follow-up task filed for someone else.\n\
         \n\
         **If — and only if — a finding genuinely cannot or should not be fixed within\n\
         this revision's scope**, you must EXPLICITLY SURFACE that in your response:\n\
         state which finding you are not fixing and exactly why (technical blocker,\n\
         out-of-scope dependency, requires a decision from the repo owner, etc.). Do NOT silently\n\
         file a follow-up or leave a TODO. The default is to do the work.\n\
         \n\
         **Rejecting a finding whose premise is false is a valid outcome** — when you\n\
         have concrete, checkable evidence that a finding's premise is factually wrong,\n\
         not reproducible, or already handled, record it explicitly with:\n\
         \n\
         ```sh\n\
         \"$BOSS_BIN\" propose finding-disposition --finding <id> --disposition rejected_premise|not_reproducible|already_handled --evidence \"<checkable evidence>\"\n\
         ```\n\
         \n\
         Cite something checkable in `--evidence` (a `file:line` reference, a backticked\n\
         test/command/symbol, or a quoted passage from the task description). Never reject or skip\n\
         a finding silently.\n\
         \n\
         Rejections are checked by the repo owner when you reject more than half of these findings or\n\
         any critical or high one: the engine then refuses `delivered` and `no-changes-needed` until\n\
         you declare the run blocked with the confirm-or-overturn question (the refusal gives the exact\n\
         command). A rejection the owner overturns must be fixed, not rejected again.\n\
         \n\
         **A finding that lists a `Required resolution` of `scope_disposition`** asks for a recorded\n\
         disposition instead of a code change, and its `Resolution rationale` says what that record\n\
         must say. Resolve it with `--disposition scope_disposition` and checkable evidence that cites\n\
         the PR, commit, or `file:line` named in that rationale. Unrelated checkable evidence is refused;\n\
         a real disagreement is a rejection. This is the resolution the finding asked for, not a rejection:\n\
         the repo owner must confirm the scope before you finish (the refusal gives the decision command).\n\
         It is accepted only for a finding that lists that resolution;\n\
         a finding you dispute is still a rejection. Recording `scope_disposition` does not\n\
         auto-create a follow-up task. Declare the deferred work explicitly BEFORE recording the\n\
         disposition, naming the finding and classifying it as `later` (candidate for reviewer\n\
         triage) or `blocked` (recorded origin gap or compact decision, no task created):\n\
         \n\
         ```sh\n\
         \"$BOSS_BIN\" propose deferred-scope --finding <id> --category later --summary \"<what is left>\" --reason \"<why>\"\n\
         \"$BOSS_BIN\" propose deferred-scope --finding <id> --category blocked --blocker-kind <access|credentials|hardware-environment|owner-decision|other> --unblock \"<what unblocks it>\" --summary \"<what is blocked>\" --reason \"<why>\"\n\
         ```\n\
         \n",
        origin.describe(),
        result.findings.len()
    );
    append_rendered_findings(&mut out, result);
    out
}

/// Append each finding section and the review summary. Shared with
/// post-merge follow-up briefs so description-only and mixed shapes list
/// the same finding text as a pre-merge revision.
pub(crate) fn append_rendered_findings(out: &mut String, result: &ReviewResult) {
    let severity_rank = |s: &ReviewFindingSeverity| match s {
        ReviewFindingSeverity::Critical => 0u8,
        ReviewFindingSeverity::High => 1,
        ReviewFindingSeverity::Medium => 2,
        ReviewFindingSeverity::Low => 3,
    };
    let mut findings = result.findings.clone();
    findings.sort_by_key(|f| severity_rank(&f.severity));

    for f in &findings {
        let loc = f.location.as_deref().map(|l| format!(" ({l})")).unwrap_or_default();
        let category = f.category.as_str();
        // Findings without ids or sources get no identity or provenance lines.
        let id_line =
            f.id.as_deref()
                .map(|id| format!("**Finding id:** `{id}`  \n"))
                .unwrap_or_default();
        let sources_line = if f.sources.is_empty() {
            String::new()
        } else {
            format!(
                "**Sources:** {}  \n",
                f.sources
                    .iter()
                    .map(|source| format!("`{source}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        // Only a structured resolution is rendered; a rationale without one is
        // dropped so the parsed value cannot disagree with the rendered text.
        let resolution_line = f
            .required_resolution
            .map(|resolution| {
                let rationale = f
                    .resolution_rationale
                    .as_deref()
                    .map(|r| format!("**Resolution rationale:** {}  \n", r.trim().replace('\n', " ")))
                    .unwrap_or_default();
                format!("**Required resolution:** `{}`  \n{rationale}", resolution.as_str())
            })
            .unwrap_or_default();
        out.push_str(&format!(
            "### [{severity}] {title}\n\
             {id_line}{sources_line}{resolution_line}\
             **File:** `{file}`{loc}  \n\
             **Category:** {category}  \n\
             **Confidence:** {confidence}\n\n\
             {detail}\n\n",
            severity = f.severity.as_str(),
            title = f.title,
            file = f.file,
            category = category,
            confidence = f.confidence.as_str(),
            detail = f.detail,
        ));
    }

    out.push_str(&format!("**Review summary:** {}\n", result.summary));
}

pub(crate) fn format_reviewed_sha_suffix(head_sha: &str) -> String {
    if head_sha.is_empty() {
        String::new()
    } else {
        format!(" of `{head_sha}`")
    }
}

pub(crate) fn format_comment_finding_bullet(f: &ReviewFinding, include_confidence: bool) -> String {
    let loc = f.location.as_deref().map(|l| format!(" ({l})")).unwrap_or_default();
    let confidence = if include_confidence {
        format!(" ({} confidence)", f.confidence.as_str())
    } else {
        String::new()
    };
    let detail = f
        .detail
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "- **[{severity}] {title}** — `{file}`{loc}, {category}{confidence}: {detail}\n",
        severity = f.severity.as_str(),
        title = f.title,
        file = f.file,
        category = f.category.as_str(),
    )
}

/// The one PR comment that carries the findings revision bar `bar` stopped
/// from minting a revision (see [`crate::findings_below_bar`]). The findings stay visible to the PR's
/// author and reviewers; they just do not start a revision cycle.
///
/// `head_sha` is the reviewed commit; an empty one is left out.
pub fn render_below_bar_comment(findings: &[&ReviewFinding], head_sha: &str, bar: AlwaysOnCategoryBar) -> String {
    let reviewed = if head_sha.is_empty() {
        String::new()
    } else {
        format!(" of `{head_sha}`")
    };
    let why = match bar {
        AlwaysOnCategoryBar::HighOrAbove => {
            "low- or medium-severity finding(s). Only high or critical findings start a revision on this PR"
        }
        _ => {
            "low-severity finding(s) in categories that normally start a revision. They are below the \
             revision bar for this PR"
        }
    };
    let mut out = format!(
        "Automated review{reviewed} found {} {why}, so no revision was started. Fix them if they are \
         cheap, or leave them.\n\n",
        findings.len()
    );
    for f in findings {
        out.push_str(&format_comment_finding_bullet(f, false));
    }
    out
}

/// Shared CLAUDE.md body for every read-only review worker — the leaf
/// reviewer ([`render_reviewer_claude_md`]) and the consolidating supervisor
/// ([`crate::supervisor_render::render_supervisor_claude_md`]). Both roles
/// share the read-only mandate, the `gh --repo` note, the workspace section,
/// and the read-only VCS section verbatim; only the opening sentence, the
/// last forbidden-actions bullet (which permitted write it excepts), the
/// paragraph(s) describing that one permitted write, and any extra
/// role-specific sentence in the workspace section actually differ. Keeping
/// this body in one place means a change to the shared sections (or this
/// rationale) never has to be made twice.
///
/// This file is handed to every reviewer regardless of which delivery
/// contract its task prompt actually uses — the legacy artifact/transcript
/// path ([`render_reviewer_initial_prompt`]) or the review-batch
/// `boss propose review-report` path ([`render_batch_reviewer_initial_prompt`]).
/// It must therefore authorise both here rather than naming only the
/// legacy `ReviewResult` write as "the one permitted write": a batch
/// member that took that literally at its word would read `boss propose`
/// as forbidden by the line below it (`cube pr create`/`cube pr update` or
/// any Boss PR helper) and could decline to submit its report at all.
///
/// `-R {workspace_path}` makes every jj invocation resolve against the
/// checkout regardless of a caller's cwd. Codex reviewers now inherit the
/// checkout as their cwd, while other delivery paths may not; keeping the
/// explicit root is therefore both robust and harmless.
///
/// `absolute_paths` and `boundaries_and_coordinator` are shared blocks
/// supplied by the engine rather than owned here: the same text is used
/// verbatim by other engine-side agent prompts, and duplicating it in this
/// crate would let the copies drift. `absolute_paths` is the
/// `## Always use absolute paths` block — every worker kind gets it, because
/// the harness behaviour it steers around is not reviewer-specific — and
/// `boundaries_and_coordinator` is interpolated as the final section, so it
/// should start at the `## Boundaries` heading.
pub(crate) struct ReviewWorkerRoleRules<'a> {
    pub role_heading: &'a str,
    pub intro: &'a str,
    pub last_forbidden_bullet: &'a str,
    pub permitted_write_section: &'a str,
    pub workspace_extra: &'a str,
}

pub(crate) fn render_review_worker_claude_md(
    role: ReviewWorkerRoleRules<'_>,
    lease_id: &str,
    workspace_path: &str,
    absolute_paths: &str,
    boundaries_and_coordinator: &str,
) -> String {
    let ReviewWorkerRoleRules {
        role_heading,
        intro,
        last_forbidden_bullet,
        permitted_write_section,
        workspace_extra,
    } = role;
    format!(
        "# Boss {role_heading} rules\n\
         \n\
         {intro}\n\
         \n\
         {repo_instructions}\
         A finding must never require the worker to violate those rules. \
         Screenshot evidence lives in Boss attachments; see **Repo rules take \
         precedence** in your task prompt.\n\
         \n\
         ## Read-only mandate (HARD CONSTRAINT)\n\
         \n\
         **You MUST NOT change the PR or its branch in any way.**\n\
         \n\
         Forbidden actions (tool calls for these are denied):\n\
         \n\
         - Editing any file, or writing any file inside this workspace or any\n\
           sibling worker workspace (`Edit`, `Write` under the workspaces root).\n\
         - Committing or pushing (`jj git push`, `git push`).\n\
         - Opening, merging, closing, editing, or commenting on a PR\n\
           (`gh pr create/merge/close/edit/comment/review`).\n\
         - Interacting with GitHub issues in any write capacity.\n\
         - {last_forbidden_bullet}\n\
         \n\
         {permitted_write_section}\
         ## `gh` requires `--repo` in this workspace\n\
         \n\
         `gh` cannot auto-detect the repo in a jj workspace (there is no `.git`\n\
         directory at the root — only `.jj/`). Your initial task prompt states\n\
         the concrete repo slug. Pass `--repo <owner/repo>` on every `gh`\n\
         command: `gh pr view`, `gh pr diff`, `gh pr checks`, `gh api`, etc.\n\
         \n\
         ## Your workspace\n\
         \n\
         - Workspace path: `{workspace_path}`\n\
         - Cube lease id: `{lease}`\n\
         \n\
         The workspace is already checked out to the PR head. {workspace_extra}Lease held for\n\
         the lifetime of this run. Do not lease, release, or mutate cube\n\
         state.\n\
         \n\
         {absolute_paths}\
         \n\
         ## VCS (read-only)\n\
         \n\
         Use `jj` for read-only navigation. Do not push or modify history.\n\
         Your session's current working directory may not be inside the\n\
         checkout, so bare `jj log`/`jj show`/`jj diff` can fail with no `.jj`\n\
         found — always pass `-R {workspace_path}` explicitly:\n\
         \n\
         - `jj log -R {workspace_path} --ignore-working-copy --no-pager`,\n\
           `jj show -R {workspace_path} --ignore-working-copy --no-pager --git`,\n\
           `jj diff -R {workspace_path} --ignore-working-copy --no-pager --git` — browse history and diffs.\n\
         - `gh pr diff <url>` — fetch the PR diff.\n\
         - `gh pr view <url>` — read the PR description.\n\
         \n\
         {boundaries_and_coordinator}",
        role_heading = role_heading,
        intro = intro,
        last_forbidden_bullet = last_forbidden_bullet,
        permitted_write_section = permitted_write_section,
        workspace_extra = workspace_extra,
        lease = lease_id,
        repo_instructions = crate::blocks::REPO_INSTRUCTIONS_SECTION,
        workspace_path = workspace_path,
        absolute_paths = absolute_paths,
        boundaries_and_coordinator = boundaries_and_coordinator,
    )
}

/// Render the CLAUDE.md for a reviewer worker.
///
/// Reviewer workers operate **read-only**: they read PR diffs and workspace
/// files but must not write, push, or post to GitHub. This CLAUDE.md
/// prominently states that mandate and omits PR-creation / VCS-push
/// guidance entirely (those actions are also blocked by the reviewer denylist,
/// so this is the belt that accompanies that suspenders layer).
///
/// The workspace is already checked out to the PR head SHA, so the reviewer
/// can read files directly without `gh pr diff` for every lookup.
///
/// See [`render_review_worker_claude_md`] for the shared body and the
/// rationale behind its shape.
pub fn render_reviewer_claude_md(
    lease_id: &str,
    workspace_path: &str,
    absolute_paths: &str,
    boundaries_and_coordinator: &str,
) -> String {
    render_review_worker_claude_md(
        ReviewWorkerRoleRules {
            role_heading: "reviewer",
            intro: "You are running inside a Boss-managed **reviewer** session. The engine\n\
                    spawned you in a leased cube workspace checked out to the PR head.",
            last_forbidden_bullet: "Running `cube pr create`/`cube pr update` or any Boss PR helper —\n\
               this does NOT include the `\"$BOSS_BIN\" propose review-report` or\n\
               `\"$BOSS_BIN\" propose review-verdict` call named below, which is not\n\
               a Boss PR helper: it reports findings, it does not touch the PR.",
            permitted_write_section: "**The permitted review delivery** is whichever single delivery your task\n\
             prompt actually names:\n\
             \n\
             - If it names an engine-owned `ReviewResult` artifact path\n\
               (also exported as `$BOSS_STRUCTURED_OUTPUT`): write your\n\
               `ReviewResult` JSON there.\n\
             - If it instead names a review-report body-file path and a\n\
               `\"$BOSS_BIN\" propose review-report` command: write the report JSON to\n\
               that body file, then run exactly that one `\"$BOSS_BIN\" propose` call to\n\
               submit it.\n\
             - If it instead names a verdict body-file path and a\n\
               `\"$BOSS_BIN\" propose review-verdict` command: write the verdict JSON to\n\
               that body file, then run exactly that one `\"$BOSS_BIN\" propose` call to\n\
               submit it.\n\
             \n\
             `\"$BOSS_BIN\" propose` is a local call to the engine control socket, not\n\
             a write to the PR or repo. Each path is OUTSIDE every worker workspace,\n\
             so making that one write (or write-then-submit) does not violate the\n\
             read-only mandate. Do not write anywhere else, and do not use any other\n\
             Boss PR helper. Effort-escalation proposals are also permitted.\n\
             \n\
             Anything you would \"fix\", describe as a finding in that output\n\
             instead. Your feedback stays inside Boss — **it is never posted to\n\
             GitHub**.\n\
             \n\
             Allowed read-only tools: `grep`, `find`, `cat`, `head`, `tail`,\n\
             `Read`, `jj log`, `jj show`, `jj diff`, `gh pr view`, `gh pr diff`,\n\
             `gh pr list`, and similar read-only operations.\n\
             \n",
            workspace_extra: &format!(
                "You can read\n\
                 changed files and surrounding context directly — use `Read`, `cat`,\n\
                 `grep`, etc. on files in `{workspace_path}` (use the absolute path;\n\
                 your session's current working directory is not guaranteed to be\n\
                 inside the checkout — see VCS below). No need to use\n\
                 `git show <sha>:<path>` or fetch files via `gh`.\n\
                 \n\
                 "
            ),
        },
        lease_id,
        workspace_path,
        absolute_paths,
        boundaries_and_coordinator,
    )
}

/// Compose the initial-prompt for a `pr_review` execution (design §2, §12).
///
/// `brief` is the engine-assembled work-item packet: the producing task's
/// title and description (plus the chain-root brief for a revision), the
/// live-fetched design-doc section when the item belongs to a project with
/// a design doc, declared deferred-scope proposals, and any unresolved
/// inputs. A missing brief input (work-item description or revision ask) is
/// one the reviewer must raise as a blocking finding rather than skip; an
/// engine-side design-doc fetch/resolve failure is reported separately and
/// must NOT become a blocking finding — an operator attention is already
/// filed for it, and no revision can fix an engine-side fetch.
///
/// `pr_url` is the PR to review.
///
/// `scope` controls which rubric is rendered:
/// - [`ReviewScope::Code`] — the full code rubric (correctness, regressions,
///   architecture, tests, edge cases), plus a fallback note to switch to the
///   docs rubric if all changed files turn out to be documentation files.
/// - [`ReviewScope::DocsOnly`] — only the light docs rubric (structure,
///   completeness, required-sections). The code rubric is omitted entirely.
///
/// `ctx` is the pre-fetched PR metadata. When `Some`, the prompt embeds the
/// base/head SHAs and changed-file list as orientation context. When `None`
/// (fetch failed), the prompt falls back to URL-only framing. In both cases
/// the reviewer workspace is at the PR head and can read files directly.
///
/// When the engine cannot pre-classify the PR (no file list available),
/// pass [`ReviewScope::Code`]; the self-detection fallback in the code rubric
/// section covers that case.
///
/// `output_path` is the absolute, engine-owned artifact path the reviewer must
/// write its legacy `ReviewResult` JSON to (see the engine's structured-output
/// artifact path). Batch reviewers use [`render_batch_reviewer_initial_prompt`]
/// instead, which submits a typed report through `boss propose`.
pub fn render_reviewer_initial_prompt(
    brief: &ReviewBriefPacket,
    pr_url: &str,
    output_path: &str,
    scope: ReviewScope,
    ctx: Option<&PrReviewContext>,
    repo_slug: &str,
) -> String {
    let rubric = render_rubric_section(&scope);
    let brief_block = crate::brief::render_brief_packet_block(brief);
    let brief_conformance = crate::brief::render_brief_conformance_rubric();
    let repo_rule_precedence = crate::blocks::REPO_RULE_PRECEDENCE_GUIDANCE;

    // Extended PR metadata block — only present when we have pre-fetched context.
    let pr_metadata_block = match ctx {
        Some(ctx) => {
            let files = if ctx.changed_files.is_empty() {
                "*(unavailable)*".to_owned()
            } else {
                ctx.changed_files
                    .iter()
                    .map(|f| format!("- `{f}`"))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            format!(
                "**Base commit:** `{base}`  \n\
                 **Head commit:** `{head}`  \n\
                 **Changed files ({n}):**\n\
                 {files}\n",
                base = ctx.base_sha,
                head = ctx.head_sha,
                n = ctx.changed_files.len(),
                files = files,
            )
        }
        None => String::new(),
    };

    // Short reference for `gh` commands — PR number is cleaner than the full
    // URL and avoids `gh` having to parse it, but fall back to URL when the
    // number is unavailable.
    let pr_ref = ctx
        .map(|c| c.pr_number.to_string())
        .unwrap_or_else(|| pr_url.to_owned());

    // Head SHA for the ReviewResult schema example — use the known SHA when
    // available so the reviewer can copy it directly rather than fetching it.
    let schema_head_sha = ctx
        .map(|c| c.head_sha.as_str())
        .unwrap_or("<sha from gh pr view --json headRefOid>");

    // When the diff is small enough, embed it directly so the reviewer
    // doesn't need a `gh pr diff` tool call.
    let embedded_diff = ctx.and_then(|c| c.diff_content.as_deref());
    let diff_step = if embedded_diff.is_some() {
        "2. The PR diff is pre-embedded in the **Embedded diff** section \
         below — no need to fetch it separately.\n"
            .to_owned()
    } else {
        format!("2. Get the diff for the annotated view: `gh pr diff {pr_ref} --repo {repo_slug}`\n")
    };
    let embedded_diff_section = match embedded_diff {
        Some(diff) => format!(
            "## Embedded diff\n\
             \n\
             Pre-fetched at review time. Read it carefully before forming \
             findings.\n\
             \n\
             ```diff\n\
             {diff}\n\
             ```\n\
             \n"
        ),
        None => String::new(),
    };

    let (diff_step, embedded_diff_section) = if let Some(rem) = ctx.and_then(|c| c.remediation_review.as_ref()) {
        crate::delta_render::render_remediation_diff_sections(embedded_diff, rem, &pr_ref, repo_slug)
    } else {
        (diff_step, embedded_diff_section)
    };

    // 2026-07-01 revision-review experiment: when this pass was triggered by
    // a revision's push (not the PR's first review), tell the reviewer what
    // was already reviewed so it can prioritise the delta — while explicitly
    // overriding diff-only scoping for whole-PR-state defects a delta view
    // would miss (the motivating incident: a crate extraction left two
    // complete copies of the same module in the PR).
    let independent_exception_block = crate::delta_render::render_unscoped_exception_block(ctx);
    let revision_context_block = if let Some(rem) = ctx.and_then(|c| c.remediation_review.as_ref()) {
        crate::delta_render::render_batch_remediation_scope_block(
            rem,
            embedded_diff.is_some_and(|d| !d.trim().is_empty()),
        )
    } else {
        match ctx.and_then(|c| c.last_reviewed_sha.as_deref()) {
            Some(last_sha) if !last_sha.is_empty() => format!(
                "## Reviewing a revision\n\
             \n\
             This PR was already reviewed up to commit `{last_sha}`. Since then, a \
             revision (CI-fix, conflict-resolution, operator-filed, or a prior \
             automated-reviewer revision) pushed new commits. **Prioritise the \
             delta since `{last_sha}`** — content already reviewed and accepted \
             does not need re-litigating unless the new commits touch it.\n\
             \n\
             **Do not scope your review to a diff-only view, however.** Some \
             defects are only visible from the PR's whole current state, not \
             from the new commits' diff alone. Concretely: a revision might \
             extract a module into its own crate but leave the original copy in \
             place, so the PR now ships two complete copies of the same code \
             (e.g. one under `blob/`, one in the new crate) — a delta-only \
             reviewer sees only \"new crate added\" and \"nothing removed\" as \
             two unremarkable hunks and misses the duplication entirely. Before \
             concluding the PR is clean, cross-check the full changed-file list \
             and the current workspace contents (not just the new commits) for \
             this class of whole-PR-state defect.\n\
             \n"
            ),
            _ => String::new(),
        }
    };

    // Both-parents deletion tripwire, independent of any stated rationale.
    // When the engine deterministically found merged-parent surfaces this
    // resolution removed, the reviewer receives them as authoritative,
    // must-address context — independent of any "supersedes" narrative.
    let merged_parent_deletion_block = ctx
        .map(|c| render_merged_parent_deletion_block(&c.merged_parent_deletions))
        .unwrap_or_default();

    // Supersession-language check: deterministic supersession-language scan of the PR
    // narrative. When present, the reviewer must verify a design-doc citation
    // for each flagged claim.
    let supersession_flag_block = ctx
        .map(|c| crate::blocks::render_supersession_flag_block(&c.supersession_flags))
        .unwrap_or_default();

    // Mechanical assist for the agent-isms "Boss-construct references"
    // sub-rule: a deterministic sweep of the PR title/description and added
    // diff lines for bare T<n>/P<n> tokens, each forced into an explicit
    // disposition rather than a judgment call the reviewer can reason past.
    let boss_construct_sweep_block = ctx
        .map(|c| crate::blocks::render_boss_construct_sweep_block(&c.boss_construct_refs))
        .unwrap_or_default();

    format!(
        "# PR review\n\
         \n\
         You are an independent PR reviewer. Your ONLY job is to review the \
         PR and produce a single structured `ReviewResult` JSON. You MUST NOT \
         change the PR in any way: no commits, no pushes, no `gh` writes, no \
         edits to repo files or branches, no comments on GitHub. You operate \
         **read-only** on the PR. Your file write is your `ReviewResult` \
         JSON, to the engine-owned artifact path below (outside the repo). Effort-escalation proposals are also permitted. \
         Anything you would \"fix\" you instead describe as a \
         finding. Posting to GitHub is prohibited — your feedback stays inside \
         Boss as an internal revision.\n\
         \n\
         ## `gh` requires `--repo` in this workspace\n\
         \n\
         This repo is `{repo_slug}`. `gh` cannot auto-detect the repo in a jj \
         workspace (there is no `.git` directory at the root — only `.jj/`). \
         Pass `--repo {repo_slug}` on every `gh` command: `gh pr view`, \
         `gh pr diff`, `gh pr checks`, `gh api`, etc.\n\
         \n\
         ## PR under review\n\
         \n\
         {brief_block}\
         **PR:** {pr_url}\n\
         {pr_metadata_block}\n\
         {revision_context_block}{independent_exception_block}\
         {merged_parent_deletion_block}\
         {supersession_flag_block}\
         {boss_construct_sweep_block}\
         {brief_conformance}\
         {repo_rule_precedence}\
         ## Review steps\n\
         \n\
         1. Your workspace is already checked out to the PR head — read \
            changed files directly with `Read`, `cat`, `grep`, etc.\n\
         {diff_step}\
         3. Get the PR description: `gh pr view {pr_ref} --repo {repo_slug}`\n\
         4. Read changed files and surrounding context using `Read`, `cat`, \
            `grep`, `jj show`, etc. — no writes to repo files.\n\
         5. Produce the `ReviewResult` JSON (schema below) and deliver it as \
            described in **Required output**{legacy_delivery_step_clause}.\n\
         \n\
         {embedded_diff_section}\
         {rubric}\n\
         ## Speed/comprehensiveness balance\n\
         \n\
         Prefer **fast, high-signal feedback** over exhaustive analysis. \
         Every PR may now pass through up to ~3 produce→review→revise cycles, \
         so do NOT excessively lengthen turnaround. Spend your scrutiny budget \
         on correctness and regressions first. If in doubt about a \
         non-critical suggestion, you MAY offer it WITHOUT deep analysis \
         and mark it `low` severity and `low` confidence — the revising \
         worker decides whether to apply it.\n\
         \n\
         {required_changes_guidance}\
         ## Required output — CRITICAL\n\
         \n\
         **Primary (required):** write your single `ReviewResult` JSON object \
         to this exact file — nothing else, just the \
         JSON:\n\
         \n\
         `{output_path}`\n\
         \n\
         This path is also exported as `$BOSS_STRUCTURED_OUTPUT`. It lives \
         outside every repo/workspace, so writing it is the one write you are \
         permitted (it does not touch the PR). The engine reads and \
         schema-validates this file; if it is missing or invalid the engine \
         will ask you to write it again.\n\
         \n\
         **Also (fallback):** end your final message with the same \
         `ReviewResult` JSON in a fenced ` ```json ` block as the LAST content \
         in your message — nothing follows the closing ` ``` `. This is a \
         backstop the engine uses only if the file is unreadable. No other \
         terminal action is permitted.\n\
         \n\
         {scope_disposition_guidance}\
         Schema:\n\
         \n\
         ```jsonc\n\
         {{\n\
           \"pr_url\": \"{pr_url}\",\n\
           \"head_sha\": \"{schema_head_sha}\",\n\
           \"summary\": \"<one-paragraph overall assessment>\",\n\
           \"revision_warranted\": true,\n\
           \"findings\": [\n\
             {{\n\
               \"severity\": \"critical | high | medium | low\",\n\
               \"category\": \"correctness | regression | architecture | readability | tests | edgecase | duplication | deferred_scope | agent_isms\",\n\
               \"file\": \"path/to/file.rs\",\n\
               \"location\": \"fn foo, ~L42\",\n\
               \"title\": \"<short scannable title>\",\n\
               \"detail\": \"<concrete description + what to change>\",\n\
               \"confidence\": \"high | medium | low\"\n\
               // set `required_resolution`: \"scope_disposition\" and `resolution_rationale` only when the finding accepts a recorded disposition instead of a code change\n\
             }}\n\
           ],\n\
           \"regression_check\": {{\n\
             \"performed\": true,\n\
             \"suspected_deletions\": []\n\
           }}\n\
         }}\n\
         ```\n\
         \n\
         Rules:\n\
         \n\
         - Omit `required_resolution` and `resolution_rationale` unless the finding is satisfied by a \
           recorded scope disposition instead of a code change. When `required_resolution` is set, \
           `resolution_rationale` is required and must not be empty.\n\
         - `revision_warranted`: set to `true` when there is at least one \
           finding at `critical`/`high` severity, or any finding with \
           `category: \"regression\"`, `category: \"duplication\"`, \
           `category: \"deferred_scope\"`, or `category: \"agent_isms\"`, \
           at medium severity or above on automatic pre-merge reviews; lower findings are posted as a comment. \
           Explicit manual and post-merge reviews use separate gates. Rate severity by real impact. Set to \
           `false` for findings that are purely `medium`/`low` \
           correctness/style (the engine applies its own gate on top).\n\
         - `regression_check.performed` MUST be `true` — you cannot skip the \
           deletion check. Always set `suspected_deletions: []`; regression \
           findings go in `findings` with `category: \"regression\"` and the \
           engine derives this list automatically — do NOT populate it.\n\
         - `findings` may be empty if the PR is clean. `revision_warranted` \
           must then be `false`.\n\
         - `location` is optional (omit the key if the finding applies to the \
           whole file).\n\
         - Do NOT post this JSON to GitHub or as a PR comment. It stays \
           inside Boss.\n",
        brief_block = brief_block,
        brief_conformance = brief_conformance,
        repo_rule_precedence = repo_rule_precedence,
        required_changes_guidance = crate::blocks::REQUIRED_CHANGES_IN_DETAIL_GUIDANCE,
        scope_disposition_guidance = crate::scope_gate_prompt::SCOPE_DISPOSITION_GUIDANCE,
        pr_url = pr_url,
        output_path = output_path,
        legacy_delivery_step_clause = LEGACY_DELIVERY_STEP_CLAUSE,
        pr_metadata_block = pr_metadata_block,
        revision_context_block = revision_context_block,
        merged_parent_deletion_block = merged_parent_deletion_block,
        supersession_flag_block = supersession_flag_block,
        boss_construct_sweep_block = boss_construct_sweep_block,
        pr_ref = pr_ref,
        diff_step = diff_step,
        embedded_diff_section = embedded_diff_section,
        schema_head_sha = schema_head_sha,
        rubric = rubric,
        repo_slug = repo_slug,
    )
}

/// Tail of review step 5 in the legacy `ReviewResult` prompt: it names the two
/// channels the engine reads for a non-batch reviewer (the artifact file, then
/// the fenced JSON in the final message as a fallback).
/// [`render_batch_reviewer_initial_prompt`] drops it, because a batch member
/// delivers only through `boss propose review-report`.
const LEGACY_DELIVERY_STEP_CLAUSE: &str = " — write it to the artifact file, and also include it as a fenced \
     ` ```json ` block at the end of your final message";

/// Render a batch-review leaf prompt. This reuses the complete legacy review
/// context and rubric while replacing its artifact/transcript delivery
/// section with the live `boss propose review-report` contract.
pub fn render_batch_reviewer_initial_prompt(
    brief: &ReviewBriefPacket,
    destination: &ReviewerReportDestination,
    scope: ReviewScope,
    ctx: Option<&PrReviewContext>,
    repo_slug: &str,
) -> String {
    let legacy = render_reviewer_initial_prompt(
        brief,
        &destination.pr_url,
        &destination.body_path,
        scope,
        ctx,
        repo_slug,
    );
    let (prefix, _) = legacy
        .split_once("## Required output — CRITICAL")
        .expect("reviewer prompt contains its output section");
    // A batch member's report is read only from its `review-report`
    // proposal, so the legacy step's artifact/final-message delivery clause
    // would ask for a second copy of the JSON that nothing reads.
    let prefix = prefix
        .replace(LEGACY_DELIVERY_STEP_CLAUSE, "")
        // A leaf report has a `required_changes` array for the list.
        .replace(
            crate::blocks::REQUIRED_CHANGES_IN_DETAIL_GUIDANCE,
            crate::blocks::REQUIRED_CHANGES_GUIDANCE,
        )
        .replace("ReviewResult", "review report");
    format!(
        "{prefix}## Required output — CRITICAL\n\
         \n\
         You must submit exactly one structured review report while this session is alive.\n\
         \n\
         1. Write the JSON object below to this exact engine-owned body file:\n\
         \n\
         `{body_path}`\n\
         \n\
         2. Submit it immediately with:\n\
         \n\
         ```sh\n\
         \"$BOSS_BIN\" propose review-report --batch-id {batch_id} --target-sha {target_sha} --body-file \"{body_path}\"\n\
         ```\n\
         \n\
         The command validates the report immediately. If it rejects the file, correct the\n\
         reported field errors and submit again before ending your turn. Do not put the JSON\n\
         in your final response: transcript recovery is intentionally unavailable for batch\n\
         reviews. The one body-file write and this local `\"$BOSS_BIN\" propose` call are permitted;\n\
         do not edit repository files or publish anything.\n\
         \n\
         This is static analysis only. Do not run builds, tests, formatters, generators, or\n\
         executable code. When a finding would need execution to establish conclusively, set\n\
         `needs_runtime_verification` to `true`.\n\
         \n\
         Schema:\n\
         \n\
         ```jsonc\n\
         {{\n\
           \"batch_id\": \"{batch_id}\",\n\
           \"pr_url\": \"{pr_url}\",\n\
           \"target_sha\": \"{target_sha}\",\n\
           \"phase\": \"{phase}\",\n\
           \"summary\": \"<one-paragraph overall assessment>\",\n\
           \"coverage\": {{\n\
             \"files_inspected\": [\"path/to/file.rs\"],\n\
             \"files_omitted\": [],\n\
             \"limitations\": [\"<static-analysis limitation, if any>\"]\n\
           }},\n\
           \"findings\": [\n\
             {{\n\
               \"severity\": \"critical | high | medium | low\",\n\
               \"category\": \"correctness | regression | architecture | readability | tests | edgecase | duplication | deferred_scope | agent_isms\",\n\
               \"confidence\": \"high | medium | low\",\n\
               \"file\": \"path/to/file.rs\",\n\
               \"location\": \"fn foo, ~L42\",\n\
               \"title\": \"<short scannable title>\",\n\
               \"problem\": \"<concrete defect; for a re-raise, start problem with New evidence: and its evidence block>\",\n\
               \"impact\": \"<why the defect matters>\",\n\
               \"suggested_fix\": \"<specific repair>\",\n\
               \"static_evidence\": \"<file and code-path evidence>\",\n\
               \"needs_runtime_verification\": false\n\
               // add \"required_changes\": [\"<change>\", \"<change>\"] only when the finding needs two or more changes\n\
             }}\n\
           ]\n\
         }}\n\
         ```\n\
         \n\
         `findings` may be empty. Omit `location` when it does not apply. Report evidence;\n\
         do not include a `revision_warranted` field and do not decide the final verdict.\n",
        batch_id = destination.batch_id,
        pr_url = destination.pr_url,
        target_sha = destination.target_sha,
        phase = destination.phase.as_str(),
        body_path = destination.body_path,
    )
}

/// Render the authoritative merged-parent deletion-tripwire block.
/// `deletions` are engine-computed, rename/move-aware descriptions of
/// surfaces a merged parent added and this resolution removed. Returns an empty
/// string when there are none, so the caller can unconditionally interpolate it.
///
/// This is deliberately **rationale-independent**: it is anchored on the fact
/// that a merged parent lost functionality, not on the worker's stated purpose.
/// The engine additionally halts auto-progression on a non-empty set (see
/// `finalize_pr_review_pass`); this block ensures the reviewer also treats each
/// entry as a gating regression rather than accepting a "supersedes" narrative.
pub(crate) fn render_merged_parent_deletion_block(deletions: &[String]) -> String {
    if deletions.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    out.push_str("## Merged-parent deletion tripwire (engine-computed) — CRITICAL\n\n");
    out.push_str(
        "This PR resolves a merge / forward-port. The engine diffed the \
         resolution against **both merge parents** (not just `main`) and found \
         that it **removes surfaces a MERGED parent added** — functionality that \
         already landed and that this resolution drops. This is the \
         Forward-port failure class: a forward-port deleting a just-merged \
         feature and calling it \"superseded\".\n\n\
         This finding is **rationale-independent** — it is anchored on the fact \
         that a merged parent lost functionality, NOT on the worker's stated \
         purpose. A \"supersedes\" / \"obsoletes\" narrative does NOT clear it.\n\n\
         For EACH removed surface below, raise a `regression` finding UNLESS the \
         PR cites a specific design doc + section that authorises the removal AND \
         that section actually supports it. Absent such a citation the surface \
         must be restored (integrate both parents) or the resolution escalated to \
         an operator — it must not ship silently.\n\n\
         Removed merged-parent surfaces (engine-computed, rename/move-aware):\n\n",
    );
    for d in deletions {
        out.push_str(&format!("- {d}\n"));
    }
    out.push('\n');
    out
}

pub(crate) const MIRROR_TESTS_RUBRIC: &str = "- **Mirror tests** *(first-class, explicit check)* — flag every \
               newly added test that restates production data or structure in a \
               second, hand-maintained copy and asserts the two agree: a \
               hand-written list of constants compared against a registry, a \
               count assertion (especially with an offset like `len() + 1`), or \
               a test that re-lists enum variants, flag names, routes or config \
               keys. Such tests fail on correct changes until the copy is also \
               updated, and pass silently when something is added but never \
               registered. Recommend one source of truth that generates both the \
               items and the list of all items, a compile-time invariant such as \
               an exhaustive match, or testing behaviour instead of inventory. \
               If a mirror seems unavoidable, the expected set must be derived \
               from the same source, not written out by hand. \
               (`category: \"tests\"`)\n";

pub(crate) const KILL_SWITCH_RUBRIC: &str = "- **Runtime kill switches** *(first-class, explicit check — applies \
               only to changes to the Boss engine that could break or degrade \
               Boss in production; skip for other repositories and non-engine \
               tools)* — any potentially breaking new behaviour in the Boss \
               engine (blocking, gating, rerouting or refusing work; \
               quota/limit enforcement; admission control; routing changes; new \
               or changed calls to GitHub or other external services, including \
               polling, sweeps, watchers and their rates; new background or \
               periodic activity; or changes to merge, review, CI or dispatch \
               flow) must ship behind an engine feature flag that turns the new \
               behaviour off at runtime with no code change, restart or \
               database edit, restoring the previous behaviour. Missing a \
               runtime kill switch for such a change is a `high`-severity \
               finding (`category: \"architecture\"`). For an ordinary \
               improvement that is not a gated trial and not explicitly \
               dark-launched in the brief, the flag must default ON (emergency \
               off switch, not a launch gate); defaulting it OFF is a \
               `medium`-severity finding (`category: \"architecture\"`).\n";

pub(crate) fn render_rubric_section(scope: &ReviewScope) -> String {
    match scope {
        ReviewScope::Code => ["## Review rubric — code PR\n\
             \n\
             Apply a **high bar**: push back only on real problems, not \
             stylistic preferences. Every finding must name a file (and \
             function/line/hunk where possible) and state **concretely what to \
             change**. Vague findings are not acceptable.\n\
             \n\
             Antigravity command-guard deliberate-evasion bypasses are low severity and not blocking; ordinary command spellings a cooperative worker could hit accidentally remain real findings (see tools/boss/docs/designs/antigravity-driver-fourth-driver-google-gemini-cli.md#hook-adapter-fail-closed-on-anything-unrecognised).\n\
             \n\
             Review for:\n\
             \n\
             - **Critical correctness** — logic errors, broken invariants, \
               mishandled errors, race conditions. (`category: \"correctness\"`)\n\
             - **Inadvertent regressions** *(first-class, explicit check)* — \
               flag anything dropped that is unrelated to the PR's stated \
               purpose. For a conflict-resolution / forward-port PR, do NOT diff \
               against `main` alone — diff against **both merge parents** (the \
               PR's prior head AND the moved base). Any file or exported surface \
               that a MERGED parent added and this resolution removes is a \
               regression **regardless of any \"supersedes\" narrative** — anchor \
               on the fact of the deletion, not the worker's stated purpose. \
               (`category: \
               \"regression\"`)\n\
             - **Supersession / obsolescence claims** *(first-class, explicit \
               check)* — if the PR body, a commit message, or a comment claims \
               one surface \"supersedes\", \"obsoletes\", \"replaces\", is \
               \"now-dead\", or is \"orphaned\" (about code a parent added), that \
               is a DESIGN decision the worker is not authorised to make \
               unilaterally. Require a specific **design-doc citation** (path + \
               section) and VERIFY it: read the cited section and confirm it \
               actually says the surface is replaced. If there is no citation, or \
               the cited section contradicts the claim (e.g. specifies the two \
               surfaces as complementary siblings), raise a `regression` finding \
               — the removal the claim justifies is presumptively wrong. A \
               component is only \"orphaned\" if something OTHER than this same \
               PR orphaned it. (`category: \"regression\"`)\n\
             - **Architectural issues** — wrong layer, missed reuse, abstraction \
               that fights the codebase's conventions. (`category: \
               \"architecture\"`)\n\
             - **Reuse/duplication** *(first-class, explicit check)* — for every substantial new construct (HTTP/API client, external-service \
               endpoints/auth/version wiring, serialization helper, retry/backoff, utility module), search the WHOLE \
               repo: grep for distinctive strings (endpoints such as `api.anthropic.com`, headers, constants or \
               helper/module names). If one exists, name its file/module and recommend reuse or shared extraction. \
               Working in isolation does not justify duplication; a necessary exception must be explicitly justified in \
               the PR description. A missing justification is itself grounds for a `category: \"duplication\"` finding. \
               On automatic pre-merge reviews, duplication findings force a revision at medium severity or above; lower \
               findings are posted as a comment. Rate severity by real impact. Explicit manual and post-merge reviews \
               use separate gates.\n\
             - **Deferred-scope hygiene** *(first-class, explicit check)* — use the Brief conformance comparison against **Task description**, or \
               **Chain-root brief** + **Revision ask**. Check (1) **Undeclared deferral**: requested scope absent from \
               the diff without an engine-recorded deferred-scope declaration. Authors record deferrals with `propose deferred-scope --category <later|blocked> ...`; do not file one yourself; (2) **Misdeclared \
               deferral**: PR body, summary or commit prose (\"## Deferred\", \"left for a followup\", \"out of scope \
               for this PR\", \"will address later\") without a matching recorded declaration; prose creates no tracked \
               record; (3) **Rejected declarations**: a refused `propose deferred-scope` call does not record scope. \
               Require a corrected, accepted proposal while the PR is open. \
               (`category: \"deferred_scope\"`) On automatic pre-merge reviews, these findings force a revision at \
               medium severity or above; lower findings are posted as a comment. Rate severity by real impact. Explicit \
               manual and post-merge reviews use separate gates. \
               This is a process gap, not a style nit. See spinyfin/mono#1968 for prose-only scope loss.\n\
             **Exception — manual/interactive verification a headless worker cannot perform**: live GUI runs, \"spawn \
               real workers and watch the app\", screenshot-based checks, physical-device checks or other infeasible \
               interactive verification need only a precise prose Deferred/Validation note, which is acceptable and \
               expected. Do NOT demand performance or a proposal; do NOT raise a `deferred_scope` finding or affect \
               `revision_warranted`; optionally mention outstanding live verification in `summary`. This narrow \
               exception does not exempt headlessly feasible code, fixes or unit/integration tests merely because they \
               are called testing.\n\
             - **Agent-isms in code comments and PR descriptions** *(first-class, \
               explicit check)* — read every new or changed comment in the diff, \
               plus the PR title and description (fetch with `gh pr view` — \
               review step 3), and flag any that only makes sense to the agent \
               that wrote it, not to a human reading it cold. **The Task / Task \
               description block elsewhere in this prompt is engine-authored \
               context about this review run, not the PR's own title or \
               description — never flag it under this check.**\n\
               (1) **Historical narration** — *code comments only.* A comment \
               that describes how the code came to be instead of what it \
               currently does (e.g. \"we used to blah blah, but that was \
               removed because foo foo\"). Comments must represent the *state* \
               of the code, not its lineage, unless that history is strongly \
               meaningful to future maintainers (a genuine gotcha, a workaround \
               for a specific external bug, a non-obvious invariant). When you \
               flag one, quote the offending comment and propose replacement \
               wording that states the current behaviour/reason instead. \
               **This does NOT apply to the PR description** — descriptions \
               exist to narrate what changed and why (\"previously X, this PR \
               makes it Y\"), so historical/narrative context there is expected \
               and must never be flagged. Do not overgeneralize the code-comment \
               rule to descriptions.\n\
               (2) **Boss-construct references** — *code comments and PR \
               title/description alike.* Neither may name a Boss work item id, \
               phase, chore, brief, or effort level. Example violation in a \
               comment: \"This implements T234 phase 7.\" Example violation in a \
               PR title/description: \"Implements T234 phase 7 per the brief.\" \
               PR descriptions are read on GitHub, where those identifiers mean \
               nothing to a human reader. Quote the offending text and propose \
               wording that describes what the code does instead of where the \
               instruction to write it came from. **There is no escape hatch \
               here — do not reason your way out of flagging a bare `T<n>`/ \
               `P<n>` token:** in every Boss-managed repo, a bare `T<n>` or \
               `P<n>` token (e.g. `T339`, `P42`) IS a Boss work-item id by \
               definition — there is no other issue tracker in this repo that \
               uses that format, so \"the file already uses T-numbers, so this \
               must be a project convention\" is never a valid inference. \
               Pre-existing `T<n>`/`P<n>` references already sitting on `main` \
               are earlier leaks of the same violation, not evidence of a \
               legitimate non-Boss tracker — they never legitimize a new one; \
               if you notice one, flag it too. Likewise, an id appearing bare \
               in this prompt's own **Task description** above (an \
               engine-authored field, not the PR's own text) is evidence FOR a \
               violation if the worker echoed it into a comment or the PR \
               body — it proves the id is Boss-internal bookkeeping, not that \
               the id is ordinary project vocabulary a human reader would \
               recognise. Every bare `T<n>`/`P<n>` token you encounter in a \
               changed comment or in the PR title/description must be \
               flagged; do not silently classify one as legitimate.\n\
               (3) **\"The operator\" / actor references** — *code comments and \
               PR title/description alike.* Neither may refer to the human \
               directing Boss as \"the operator\", nor to actors in general \
               (\"the operator requested\", \"per the operator's review\"). \
               Prefer \"We want to avoid showing a card here because...\" over \
               \"The operator requested that no card is shown here.\" Quote the \
               offending text and propose wording that states the reason \
               directly, without naming who asked for it.\n\
               (`category: \"agent_isms\"`) Any confirmed finding in this \
               dimension — whether in a code comment or in the PR \
               title/description — forces a revision at medium severity or above on automatic pre-merge reviews; \
               lower findings are posted as a comment. Rate severity by real impact. Explicit manual and post-merge reviews \
               use separate gates. As with regression, duplication, and deferred-scope findings: agent-authored scaffolding left \
               behind, in code or in the PR's own description, is a process \
               gap, not a style nit. For a finding about the PR title/description \
               itself (not a code comment), set `file` to the literal `PR \
               description` and omit `location`.\n\
             - **Code quality/readability** — fails to match surrounding style, \
               naming issues, dead/confusing code. (`category: \"readability\"`)\n\
             - **Lint/warning suppressions** — scrutinize every new \
               `#[allow(...)]`, `#[expect(...)]`, lint-disable comment, type/lint \
               ignore, or unused-variable underscoring (`_foo`) of something \
               that should instead be removed or fixed. Ask whether a more \
               correct remedy exists instead of suppressing the check: e.g. \
               `#[allow(dead_code)]` on a helper only used by tests usually \
               means the helper should be compiled under `#[cfg(test)]` (or \
               live in a test-only module) rather than silenced; an unused \
               import usually means dead code to delete, not hide. A \
               suppression is acceptable only when it is genuinely the right \
               tool (e.g. a false positive, or a documented, narrowly-scoped \
               exception) — this is a scrutiny instruction, not a blanket ban. \
               When a more correct remedy exists, raise a finding naming it. \
               (`category: \"readability\"`)\n\
             - **Test coverage gaps** — untested new behaviour, missing \
               edge-case tests. (`category: \"tests\"`)\n\
",
            MIRROR_TESTS_RUBRIC,
            KILL_SWITCH_RUBRIC,
            "- **Edge cases/gotchas** — boundary conditions, nullability, \
               concurrency, failure modes. (`category: \"edgecase\"`)\n\
             \n\
             **Docs-only fallback:** if you determine that every changed file \
             is a documentation file (`.md`, `.mdx`, `.rst`, design docs, \
             READMEs) with no source-code changes, switch to the light docs \
             rubric below and skip the code rubric above.\n\
             \n\
             - Structure and completeness of the document.\n\
             - Internal consistency (no contradictions within the doc).\n\
             - Required-sections check for design docs (problem/goals/approach \
               headings present).\n\
             \n"
        ].concat(),
        ReviewScope::DocsOnly => concat!("## Review rubric — docs-only PR\n\
             \n\
             This PR contains only documentation files. Apply the **light \
             rubric** — skip code-review concerns (correctness, regressions, \
             architecture, tests) entirely.\n\
             \n\
             Review for:\n\
             \n\
             - **Structure and completeness** — is the document well-organised \
               and does it cover what it claims to cover?\n\
             - **Internal consistency** — no contradictions within the doc; \
               claims made in one section are consistent with claims in another.\n\
             - **Required-sections check** — for design docs, verify that the \
               expected headings are present: Problem / Goal, Goals, Chosen \
               approach (or equivalent). Flag any that are absent or \
               substantively empty.\n\
             - **Task footprint plausibility** — for every design breakdown entry, \
               require numbered Major deliverables, Likely changed files (explicit \
               paths or globs with approximate counts), and Estimated size: ~N files / \
               ~M changed lines. Inspect the referenced code and callers: are the file \
               list and line estimate plausible, including tests, build wiring, and \
               mechanical edits? Flag missing or implausibly low estimates. Entries \
               over 3 major deliverables, ",
             boss_protocol::pr_file_target!(),
             " files, or 1,500 changed lines must be \
               split by the design author along capability boundaries before approval. \
               A purely mechanical file-count overage the target repo documents (moving files, a crate extraction, \
               a coordinated rename, with no behaviour change) is accepted by automatic footprint validation \
               when the entry records a non-empty `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: <what moved>` bypass; \
               that exception permits only the file-count overage, and all other footprint checks still apply. \
               Other file-count overages must be split. Follow-up shape still reshapes an over-target follow-up \
               estimate into a project, including a mechanical refactor: file that single follow-up row with \
               `boss task create` / `boss chore create` instead of accepting it through follow-up triage. \
               When the target repo does not document that exception, keep the normal split rule. \
               The one exception is an optional `Generated deletions: ~K lines (<path>, <path>)` \
               line for whole-file deletions of generated lockfiles (package-lock.json, \
               pnpm-lock.yaml, yarn.lock, Cargo.lock, MODULE.bazel.lock, go.sum, poetry.lock, \
               uv.lock, Gemfile.lock); each path must also be listed under Likely changed files \
               marked (delete), and K must be left out of the changed-line estimate. Flag any \
               other use as hiding or understating size.\n\
             \n\
             Do NOT apply the code rubric (correctness, regressions, \
             architecture, tests, edge cases) to this docs-only PR.\n\
             \n")
        .to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use crate::*;

    fn render_reviewer_initial_prompt(
        task_name: &str,
        task_description: &str,
        pr_url: &str,
        output_path: &str,
        scope: ReviewScope,
        ctx: Option<&PrReviewContext>,
        repo_slug: &str,
    ) -> String {
        super::render_reviewer_initial_prompt(
            &ReviewBriefPacket::from_task(task_name, task_description),
            pr_url,
            output_path,
            scope,
            ctx,
            repo_slug,
        )
    }

    fn render_batch_reviewer_initial_prompt(
        task_name: &str,
        task_description: &str,
        destination: &ReviewerReportDestination,
        scope: ReviewScope,
        ctx: Option<&PrReviewContext>,
        repo_slug: &str,
    ) -> String {
        super::render_batch_reviewer_initial_prompt(
            &ReviewBriefPacket::from_task(task_name, task_description),
            destination,
            scope,
            ctx,
            repo_slug,
        )
    }

    /// The reviewer rules file is handed to every reviewer regardless of
    /// which delivery contract its task prompt actually uses (legacy
    /// artifact/transcript, or review-batch `boss propose review-report`),
    /// so it must authorise whichever one the task prompt names rather than
    /// naming only the legacy `ReviewResult` write as "the one permitted
    /// write" — see `render_reviewer_claude_md`'s doc comment.
    #[test]
    fn reviewer_claude_md_authorizes_both_report_delivery_contracts() {
        let rendered = render_reviewer_claude_md("lease-1", "/tmp/ws", "", "");
        assert!(
            rendered.contains("ReviewResult"),
            "reviewer CLAUDE.md must still authorise the legacy ReviewResult artifact write"
        );
        assert!(
            rendered.contains("\"$BOSS_BIN\" propose review-report"),
            "reviewer CLAUDE.md must authorise the review-batch \"$BOSS_BIN\" propose call"
        );
        assert!(
            rendered.contains("\"$BOSS_BIN\" propose review-verdict"),
            "reviewer CLAUDE.md must authorise the solo-reviewer \"$BOSS_BIN\" propose review-verdict call"
        );
        assert!(
            rendered.contains(crate::blocks::REPO_INSTRUCTIONS_SECTION),
            "reviewer CLAUDE.md must say the instruction files are already loaded"
        );
        assert!(
            !rendered.contains("Follow the repo's instruction files at the reviewed head"),
            "reviewer CLAUDE.md must not send the reviewer off to read the instruction files"
        );
        assert!(
            rendered.contains("Screenshot evidence lives in Boss attachments"),
            "reviewer CLAUDE.md must point at attach-only screenshot evidence"
        );
        assert!(
            !rendered.contains("**The one permitted write** is your `ReviewResult`"),
            "reviewer CLAUDE.md must not categorically name ReviewResult as the only permitted write, \
             which reads as forbidding the \"$BOSS_BIN\" propose delivery a batch member's task prompt requires"
        );
    }

    #[test]
    fn reviewer_claude_md_names_the_workspace_for_jj_navigation() {
        // Delivery paths do not all guarantee a checkout cwd, so the rules
        // file must tell every reviewer to name the checkout explicitly.
        let rendered = render_reviewer_claude_md("lease-1", "/tmp/ws-for-jj", "", "");
        assert!(
            rendered.contains("jj log -R /tmp/ws-for-jj"),
            "reviewer CLAUDE.md must instruct `jj log -R <workspace>`: {rendered}"
        );
        assert!(
            !rendered.contains("- `jj log`"),
            "reviewer CLAUDE.md must not offer a bare `jj log` as a recommended navigation command: {rendered}"
        );
    }

    #[test]
    fn reviewer_prompt_includes_brief_conformance_check() {
        let prompt = render_reviewer_initial_prompt(
            "Fix the auth bug",
            "Auth middleware drops sessions on timeout.",
            "https://github.com/org/repo/pull/99",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            None,
            "org/repo",
        );
        assert!(
            prompt.contains("Brief conformance — CRITICAL"),
            "every reviewer prompt must require the brief-conformance check:\n{prompt}"
        );
        assert!(
            prompt.contains("Auth middleware drops sessions on timeout."),
            "work-item brief must be embedded:\n{prompt}"
        );
        assert!(
            prompt.contains("Do **not** trust the PR body"),
            "conformance check must forbid trusting the PR body:\n{prompt}"
        );
    }

    /// Incident 2026-12-12: a brief that said "add a screenshot of each new
    /// view to the PR" was read as requiring images in the GitHub PR body,
    /// contradicting the attach-only repo rule. The fixture brief uses that
    /// wording; the prompt must still carry repo-rule precedence and the
    /// screenshot evidence rule so the reviewer interprets the brief in
    /// that light rather than raising a missing-screenshot finding.
    #[test]
    fn reviewer_prompt_carries_repo_rule_precedence_and_screenshot_rule() {
        let fixture_brief = "Add a screenshot of each new view in the Token Usage window to the PR.";
        let prompt = render_reviewer_initial_prompt(
            "Show provider quota history",
            fixture_brief,
            "https://github.com/org/repo/pull/4771",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            None,
            "org/repo",
        );
        assert!(
            prompt.contains(fixture_brief),
            "fixture brief must be embedded so the reviewer sees the conflicting wording:\n{prompt}"
        );
        assert!(
            prompt.contains("the repo rule wins"),
            "reviewer prompt must state repo-rule precedence:\n{prompt}"
        );
        assert!(
            prompt.contains("Screenshot evidence lives in Boss attachments"),
            "reviewer prompt must state the attach-only screenshot rule:\n{prompt}"
        );
        assert!(
            prompt.contains("Do not demand images or image URLs in the PR body"),
            "reviewer prompt must forbid demanding GitHub images:\n{prompt}"
        );
        assert!(
            prompt.contains("say so as a coverage limitation"),
            "reviewer prompt must treat unseen attachments as a limitation, not a finding:\n{prompt}"
        );
        let batch = render_batch_reviewer_initial_prompt(
            "Show provider quota history",
            fixture_brief,
            &ReviewerReportDestination::builder()
                .batch_id("rvb_1")
                .pr_url("https://github.com/org/repo/pull/4771")
                .target_sha("head")
                .phase(boss_protocol::ReviewBatchPhase::PreMerge)
                .body_path("/tmp/boss-worker-output/exec.report.json")
                .build(),
            ReviewScope::Code,
            None,
            "org/repo",
        );
        assert!(batch.contains("the repo rule wins"), "{batch}");
        assert!(
            batch.contains("Screenshot evidence lives in Boss attachments"),
            "{batch}"
        );
        assert!(
            batch.contains("Missing GitHub images are not a missing deliverable"),
            "brief conformance must treat attach-only captions as delivery:\n{batch}"
        );
    }

    #[test]
    fn reviewer_initial_prompt_includes_scope_disposition_guidance_and_schema_fields() {
        let prompt = render_reviewer_initial_prompt(
            "Fix the auth bug",
            "Auth middleware drops sessions on timeout.",
            "https://github.com/org/repo/pull/99",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            None,
            "org/repo",
        );
        assert!(prompt.contains("**Required resolution.**"), "{prompt}");
        assert!(
            prompt.contains("`required_resolution`: \"scope_disposition\""),
            "{prompt}"
        );
        assert!(prompt.contains("resolution_rationale"), "{prompt}");
        assert!(
            prompt.contains("When `required_resolution` is set, `resolution_rationale` is required"),
            "{prompt}"
        );
    }

    #[test]
    fn reviewer_initial_prompt_contains_rubric_and_pr_url() {
        let prompt = render_reviewer_initial_prompt(
            "Fix the auth bug",
            "Auth middleware drops sessions on timeout.",
            "https://github.com/org/repo/pull/99",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            None,
            "org/repo",
        );
        assert!(prompt.contains("https://github.com/org/repo/pull/99"));
        assert!(prompt.contains("Fix the auth bug"));
        assert!(prompt.contains("Auth middleware drops sessions on timeout."));
        assert!(prompt.contains("regression"));
        assert!(prompt.contains("correctness"));
        assert!(prompt.contains("revision_warranted"));
        assert!(prompt.contains("regression_check"));
        assert!(prompt.contains("read-only"));
        assert!(prompt.contains("gh pr diff"));
        assert!(prompt.contains("--repo org/repo"), "prompt must include --repo flag");
        assert!(prompt.contains("org/repo"), "prompt must state the repo slug");
        // The engine reads both legacy channels for a non-batch reviewer, so
        // the review step must keep naming them.
        assert!(prompt.contains(
            "deliver it as described in **Required output** — write it to the artifact file, and also include it \
             as a fenced ` ```json ` block at the end of your final message.\n"
        ));
        // Both-parents deletion tripwire: the regression rubric must instruct diffing against
        // BOTH merge parents for forward-ports and anchoring on the fact of the
        // deletion rather than the worker's narrative.
        assert!(
            prompt.contains("both merge parents"),
            "regression rubric must require diffing against both merge parents",
        );
        // Supersession-language check: the reviewer must verify a design-doc citation for
        // supersession claims.
        assert!(
            prompt.contains("Supersession / obsolescence claims"),
            "rubric must carry the supersession-citation check",
        );
        assert!(
            prompt.contains("design-doc citation"),
            "supersession check must demand a design-doc citation",
        );
    }

    #[test]
    fn batch_reviewer_prompt_submits_body_file_in_run() {
        let destination = ReviewerReportDestination::builder()
            .batch_id("rvb_1")
            .pr_url("https://github.com/org/repo/pull/1")
            .target_sha("head_1")
            .phase(boss_protocol::ReviewBatchPhase::PreMerge)
            .body_path("/tmp/boss-worker-output/exec_1.review-result.json")
            .build();
        let prompt = render_batch_reviewer_initial_prompt(
            "Review change",
            "Inspect the implementation.",
            &destination,
            ReviewScope::Code,
            None,
            "org/repo",
        );
        assert!(
            prompt.contains("\"$BOSS_BIN\" propose review-report --batch-id rvb_1 --target-sha head_1 --body-file")
        );
        assert!(prompt.contains("needs_runtime_verification"));
        assert!(prompt.contains("transcript recovery is intentionally unavailable"));
        assert!(!prompt.contains("revision_warranted\": true"));
        // The legacy step's second copy of the JSON has no reader for a batch
        // member, and would contradict the delivery section above.
        assert!(prompt.contains(
            "5. Produce the `review report` JSON (schema below) and deliver it as described in **Required output**.\n"
        ));
        assert!(!prompt.contains("at the end of your final message"));
        assert!(!prompt.contains("write it to the artifact file"));
    }

    #[test]
    fn batch_reviewer_prompt_uses_required_changes_array_guidance() {
        let destination = ReviewerReportDestination::builder()
            .batch_id("rvb_1")
            .pr_url("https://github.com/org/repo/pull/1")
            .target_sha("head_1")
            .phase(boss_protocol::ReviewBatchPhase::PreMerge)
            .body_path("/tmp/boss-worker-output/exec_1.review-result.json")
            .build();
        let prompt = render_batch_reviewer_initial_prompt(
            "Review change",
            "Inspect the implementation.",
            &destination,
            ReviewScope::Code,
            None,
            "org/repo",
        );
        assert!(
            prompt.contains(crate::blocks::REQUIRED_CHANGES_GUIDANCE),
            "batch leaf prompt must keep the required_changes array guidance:\n{prompt}"
        );
        assert!(
            !prompt.contains(crate::blocks::REQUIRED_CHANGES_IN_DETAIL_GUIDANCE),
            "batch leaf prompt must not ask for a Required changes list inside detail:\n{prompt}"
        );
    }

    #[test]
    fn reviewer_prompt_embeds_engine_flagged_blocks_from_context() {
        let ctx = PrReviewContext {
            pr_number: 753,
            base_sha: "base".to_owned(),
            head_sha: "head".to_owned(),
            changed_files: vec!["components/PlanEventCard.tsx".to_owned()],
            diff_content: None,
            last_reviewed_sha: None,
            remediation_review: None,
            broken_main_test_exception: None,
            supersession_flags: vec!["**supersedes** — \"...supersedes t16's static badge...\"".to_owned()],
            merged_parent_deletions: vec![
                "`components/RecommendationBadge.tsx` — added by a merged parent, removed by this resolution"
                    .to_owned(),
            ],
            boss_construct_refs: Vec::new(),
        };
        let prompt = render_reviewer_initial_prompt(
            "Forward-port drill-down modal",
            "Resolve merge conflicts against main.",
            "https://github.com/org/repo/pull/753",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            Some(&ctx),
            "org/repo",
        );
        // Authoritative deletion-tripwire block.
        assert!(prompt.contains("Merged-parent deletion tripwire (engine-computed)"));
        assert!(prompt.contains("RecommendationBadge.tsx"));
        assert!(prompt.contains("rationale-independent"));
        assert!(prompt.contains("Forward-port failure class"));
        assert!(!prompt.contains("incident-002"));
        // Authoritative supersession-language block.
        assert!(prompt.contains("Supersession-claim citation check (engine-flagged)"));
        assert!(prompt.contains("supersedes"));
        let docs_prompt = render_reviewer_initial_prompt(
            "Update design doc",
            "Reconcile the design with shipped behavior.",
            "https://github.com/org/repo/pull/753",
            "/tmp/bwo/exec.json",
            ReviewScope::DocsOnly,
            Some(&ctx),
            "org/repo",
        );
        assert!(docs_prompt.contains("require design authorization"));
        assert!(docs_prompt.contains("verify a specific design doc citation"));
        assert!(!docs_prompt.contains("Apply the Supersession / obsolescence claims rubric"));
    }

    #[test]
    fn reviewer_prompt_omits_engine_blocks_when_context_clean() {
        let ctx = PrReviewContext {
            pr_number: 1,
            base_sha: "b".to_owned(),
            head_sha: "h".to_owned(),
            changed_files: vec!["src/lib.rs".to_owned()],
            diff_content: None,
            last_reviewed_sha: None,
            remediation_review: None,
            broken_main_test_exception: None,
            supersession_flags: vec![],
            merged_parent_deletions: vec![],
            boss_construct_refs: Vec::new(),
        };
        let prompt = render_reviewer_initial_prompt(
            "Add a feature",
            "Implement it.",
            "https://github.com/org/repo/pull/1",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            Some(&ctx),
            "org/repo",
        );
        assert!(!prompt.contains("Merged-parent deletion tripwire"));
        assert!(!prompt.contains("Supersession-claim citation check (engine-flagged)"));
    }

    #[test]
    fn reviewer_initial_prompt_states_workspace_at_pr_head() {
        let prompt = render_reviewer_initial_prompt(
            "Fix the auth bug",
            "Auth middleware drops sessions on timeout.",
            "https://github.com/org/repo/pull/99",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            None,
            "org/repo",
        );
        assert!(
            prompt.contains("already checked out to the PR head"),
            "prompt must state workspace is at PR head"
        );
        assert!(
            !prompt.contains("DO THIS FIRST"),
            "prompt must not have defensive 'do this first' emphasis"
        );
        assert!(
            !prompt.contains("git show"),
            "prompt must not instruct anchoring reads via git show"
        );
    }

    #[test]
    fn reviewer_initial_prompt_with_context_embeds_metadata() {
        let ctx = PrReviewContext {
            pr_number: 99,
            base_sha: "base000".to_owned(),
            head_sha: "head999".to_owned(),
            changed_files: vec!["src/main.rs".to_owned(), "tests/test.rs".to_owned()],
            diff_content: None,
            last_reviewed_sha: None,
            remediation_review: None,
            broken_main_test_exception: None,
            supersession_flags: Vec::new(),
            merged_parent_deletions: Vec::new(),
            boss_construct_refs: Vec::new(),
        };
        let prompt = render_reviewer_initial_prompt(
            "Fix the auth bug",
            "Auth middleware drops sessions on timeout.",
            "https://github.com/org/repo/pull/99",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            Some(&ctx),
            "org/repo",
        );
        assert!(prompt.contains("base000"), "prompt must include base SHA");
        assert!(prompt.contains("head999"), "prompt must include head SHA");
        assert!(prompt.contains("src/main.rs"), "prompt must list changed files");
        assert!(prompt.contains("tests/test.rs"), "prompt must list changed files");
        assert!(
            prompt.contains("gh pr diff 99 --repo org/repo"),
            "prompt must use PR number and --repo in diff command"
        );
        assert!(
            prompt.contains("already checked out to the PR head"),
            "prompt must state workspace is at PR head"
        );
        assert!(
            !prompt.contains("git show head999:"),
            "prompt must not instruct reads via git show"
        );
        assert!(
            !prompt.contains("NOT at the PR head"),
            "prompt must not warn that working tree is stale"
        );
    }

    #[test]
    fn reviewer_initial_prompt_with_embedded_diff_omits_gh_pr_diff_step() {
        let ctx = PrReviewContext {
            pr_number: 42,
            base_sha: "base111".to_owned(),
            head_sha: "head222".to_owned(),
            changed_files: vec!["src/lib.rs".to_owned()],
            diff_content: Some("diff --git a/src/lib.rs b/src/lib.rs\n+fn new() {}".to_owned()),
            last_reviewed_sha: None,
            remediation_review: None,
            broken_main_test_exception: None,
            supersession_flags: Vec::new(),
            merged_parent_deletions: Vec::new(),
            boss_construct_refs: Vec::new(),
        };
        let prompt = render_reviewer_initial_prompt(
            "Add a feature",
            "Implement the new feature.",
            "https://github.com/org/repo/pull/42",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            Some(&ctx),
            "org/repo",
        );
        assert!(
            !prompt.contains("gh pr diff 42"),
            "prompt must NOT instruct reviewer to call gh pr diff when diff is embedded"
        );
        assert!(
            prompt.contains("Embedded diff"),
            "prompt must include the embedded diff section"
        );
        assert!(
            prompt.contains("diff --git a/src/lib.rs"),
            "prompt must contain the actual diff content"
        );
        assert!(
            prompt.contains("no need to fetch it separately"),
            "prompt must tell reviewer not to fetch the diff"
        );
    }

    #[test]
    fn reviewer_initial_prompt_without_diff_content_uses_gh_pr_diff_step() {
        let ctx = PrReviewContext {
            pr_number: 42,
            base_sha: "base111".to_owned(),
            head_sha: "head222".to_owned(),
            changed_files: vec!["src/lib.rs".to_owned()],
            diff_content: None,
            last_reviewed_sha: None,
            remediation_review: None,
            broken_main_test_exception: None,
            supersession_flags: Vec::new(),
            merged_parent_deletions: Vec::new(),
            boss_construct_refs: Vec::new(),
        };
        let prompt = render_reviewer_initial_prompt(
            "Add a feature",
            "Implement the new feature.",
            "https://github.com/org/repo/pull/42",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            Some(&ctx),
            "org/repo",
        );
        assert!(
            prompt.contains("gh pr diff 42 --repo org/repo"),
            "prompt must instruct reviewer to call gh pr diff with --repo when no diff is embedded"
        );
        assert!(
            !prompt.contains("Embedded diff"),
            "prompt must NOT include the embedded diff section when diff_content is None"
        );
    }

    #[test]
    fn code_scope_prompt_contains_code_rubric_and_docs_fallback() {
        let prompt = render_reviewer_initial_prompt(
            "Fix the auth bug",
            "Auth middleware drops sessions on timeout.",
            "https://github.com/org/repo/pull/99",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            None,
            "org/repo",
        );
        assert!(prompt.contains("code PR"));
        assert!(prompt.contains("Docs-only fallback"));
        assert!(prompt.contains("light docs rubric"));
        // Code rubric categories must be present.
        assert!(prompt.contains("correctness"));
        assert!(prompt.contains("regressions"));
        assert!(prompt.contains("architecture"));
        assert!(prompt.contains("tests"));
    }

    #[test]
    fn code_scope_prompt_contains_mirror_test_guidance() {
        let prompt = render_reviewer_initial_prompt(
            "Add a feature",
            "Implement the new feature.",
            "https://github.com/org/repo/pull/42",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            None,
            "org/repo",
        );
        assert!(prompt.contains("**Mirror tests**"));
        assert!(prompt.contains("the expected set must be derived from the same source"));
    }

    /// The reuse/duplication rubric dimension (a sixth
    /// hand-rolled Anthropic Messages API client landed unflagged) must be
    /// present with the search-then-compare behaviour and the
    /// revision-forcing note — a vague one-liner would not satisfy the
    /// acceptance criterion.
    #[test]
    fn code_scope_prompt_contains_reuse_duplication_dimension() {
        let prompt = render_reviewer_initial_prompt(
            "Add a feature",
            "Implement the new feature.",
            "https://github.com/org/repo/pull/1690",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            None,
            "org/repo",
        );
        assert!(
            prompt.contains("Reuse/duplication"),
            "code rubric must contain an explicit reuse/duplication dimension"
        );
        assert!(
            prompt.contains("search the WHOLE repo"),
            "rubric must instruct searching the whole repo, not just changed files"
        );
        assert!(
            prompt.contains("grep for distinctive strings"),
            "rubric must instruct grepping for distinctive strings (endpoint/header/const)"
        );
        assert!(
            prompt.contains("api.anthropic.com"),
            "rubric must include the concrete acceptance-example anchor"
        );
        assert!(
            prompt.contains("\"duplication\""),
            "rubric must name the duplication category"
        );
        assert!(
            prompt.contains("duplication findings force a revision at medium severity or above"),
            "rubric must state duplication findings are revision-required, not advisory"
        );
        let revision_warranted_offset = prompt
            .find("`revision_warranted`: set to `true`")
            .expect("prompt must state the revision_warranted rule");
        let rule_text = &prompt[revision_warranted_offset..revision_warranted_offset + 400];
        assert!(
            rule_text.contains("category: \"regression\"") && rule_text.contains("category: \"duplication\""),
            "revision_warranted rule must cover both regression and duplication categories: {rule_text}"
        );
    }

    /// The deferred-scope hygiene rubric dimension (operator directive,
    /// 2026-07-14: reviewers must push back on undeclared/misdeclared
    /// deferred scope) must be present with all three detection modes —
    /// undeclared deferral, prose-only misdeclared deferral, and malformed
    /// markers — plus the revision-forcing note and the concrete
    /// spinyfin/mono#1968 acceptance example.
    ///
    /// This test doubles as the "run a review against a fixture PR body
    /// containing a prose ## Deferred section with no markers" acceptance
    /// check from the brief: the fixture is the task description below (a
    /// stand-in for a PR body/summary carrying prose-only deferral
    /// language), and the assertion confirms the rendered reviewer prompt
    /// instructs the reviewer to raise exactly this as a finding.
    #[test]
    fn code_scope_prompt_contains_deferred_scope_dimension() {
        let fixture_task_description = "Implement the widget importer.\n\n\
            ## Deferred\n\
            - CSV import support (left for a followup)\n\
            - Retry on transient network errors (out of scope for this PR)\n";
        let prompt = render_reviewer_initial_prompt(
            "Add widget importer",
            fixture_task_description,
            "https://github.com/spinyfin/mono/pull/1968",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            None,
            "spinyfin/mono",
        );
        assert!(
            prompt.contains("Deferred-scope hygiene"),
            "code rubric must contain an explicit deferred-scope hygiene dimension"
        );
        assert!(
            prompt.contains("Undeclared deferral"),
            "rubric must cover undeclared deferral (brief scope missing, no marker)"
        );
        assert!(
            prompt.contains("Misdeclared deferral"),
            "rubric must cover misdeclared deferral (prose deferral with no matching marker)"
        );
        assert!(
            prompt.contains("## Deferred"),
            "rubric must call out prose \"## Deferred\" sections as a misdeclaration signal"
        );
        assert!(
            prompt.contains("Rejected declarations"),
            "rubric must cover rejected deferred-scope proposals"
        );
        assert!(
            prompt.contains("spinyfin/mono#1968"),
            "rubric must cite the live spinyfin/mono#1968 undeclared-deferral incident"
        );
        assert!(
            prompt.contains("\"deferred_scope\""),
            "rubric must name the deferred_scope category"
        );
        assert!(
            prompt.contains("(`category: \"deferred_scope\"`) On automatic pre-merge reviews, these findings force a revision at medium severity or above"),
            "rubric must state deferred-scope findings are revision-required, not advisory"
        );
        // The fixture's prose-only "## Deferred" section (no [deferred-scope]
        // marker) is embedded in the task description the reviewer receives,
        // so a reviewer following the rubric above would raise exactly the
        // misdeclared-deferral finding this dimension exists to catch.
        assert!(
            prompt.contains(fixture_task_description),
            "the fixture PR body/task description must be embedded in the prompt for the reviewer to inspect"
        );
    }

    /// The agent-isms rubric dimension (operator directive: code comments
    /// and PR descriptions/titles that only make sense to the agent that
    /// wrote them — historical narration (code comments only), Boss
    /// work-item/phase/brief/effort-level references, or "the operator"/
    /// actor phrasing — are revision-required findings, not advisory nits)
    /// must be present with all three detection modes plus the
    /// revision-forcing note and the operator's own examples, and must
    /// state that historical/narrative context is expected and exempt in
    /// PR descriptions even though it is flagged in code comments.
    #[test]
    fn code_scope_prompt_contains_agent_isms_dimension() {
        let prompt = render_reviewer_initial_prompt(
            "Add a feature",
            "Implement the new feature.",
            "https://github.com/org/repo/pull/2100",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            None,
            "org/repo",
        );
        assert!(
            prompt.contains("Agent-isms in code comments and PR descriptions"),
            "code rubric must contain an explicit agent-isms dimension covering both comments and PR descriptions"
        );
        assert!(
            prompt.contains("Historical narration"),
            "rubric must cover historical-narration comments (lineage instead of current state)"
        );
        assert!(
            prompt.contains("we used to blah blah, but that was removed because foo"),
            "rubric must include the operator's historical-narration example"
        );
        assert!(
            prompt.contains("code comments only"),
            "rubric must scope historical-narration to code comments, not PR descriptions"
        );
        assert!(
            prompt.contains("This does NOT apply to the PR description")
                && prompt.contains("historical/narrative context there is expected"),
            "rubric must explicitly exempt historical/narrative context in PR descriptions"
        );
        assert!(
            prompt.contains("Boss-construct references"),
            "rubric must cover comments naming Boss work items/phases/briefs"
        );
        assert!(
            prompt.contains("This implements T234 phase 7"),
            "rubric must include the operator's Boss-construct example"
        );
        assert!(
            prompt.contains("Implements T234 phase 7 per the brief"),
            "rubric must include a Boss-construct example specific to a PR title/description"
        );
        assert!(
            prompt.contains("\"the operator\""),
            "rubric must cover comments referring to the directing human as \"the operator\""
        );
        assert!(
            prompt.contains("the operator requested\", \"per the operator's review"),
            "rubric must cover PR-description actor framing like \"the operator requested\"/\"per the operator's review\""
        );
        assert!(
            prompt.contains("We want to avoid showing a card here because")
                && prompt.contains("The operator requested that no card is shown here"),
            "rubric must include the operator's before/after example for actor references"
        );
        assert!(
            prompt.contains("code comments and PR title/description alike"),
            "rubric must state Boss-construct and actor-reference checks apply to both comments and PR descriptions"
        );
        assert!(
            prompt.contains("quote the offending comment and propose replacement"),
            "rubric must instruct the reviewer to quote the comment and propose replacement wording"
        );
        assert!(
            prompt.contains("\"agent_isms\""),
            "rubric must name the agent_isms category"
        );
        assert!(
            prompt.contains("(`category: \"agent_isms\"`) Any confirmed finding in this dimension — whether in a code comment or in the PR title/description — forces a revision at medium severity or above on automatic pre-merge reviews"),
            "rubric must state agent-isms findings are revision-required, not advisory"
        );
        let revision_warranted_offset = prompt
            .find("`revision_warranted`: set to `true`")
            .expect("prompt must state the revision_warranted rule");
        let rule_text = &prompt[revision_warranted_offset..revision_warranted_offset + 400];
        assert!(
            rule_text.contains("category: \"agent_isms\""),
            "revision_warranted rule must cover the agent_isms category: {rule_text}"
        );
        assert!(
            prompt.contains("There is no escape hatch here"),
            "rubric must close the escape hatch on the Boss-construct sub-rule"
        );
        assert!(
            prompt.contains("there is no other issue tracker in this repo that") && prompt.contains("uses that format"),
            "rubric must state every bare T<n>/P<n> token is a Boss id by definition"
        );
        assert!(
            prompt.contains("Pre-existing `T<n>`/`P<n>` references already sitting on `main`")
                && prompt.contains("never legitimize a new one"),
            "rubric must state pre-existing T<n> leaks on main never legitimize new ones"
        );
        assert!(
            prompt.contains("is evidence FOR a")
                && prompt.contains("violation if")
                && prompt.contains("Task description"),
            "rubric must state ids in the engine-authored Task description are evidence FOR a violation, not against"
        );
    }

    /// The mechanical Boss-construct-id sweep (deterministic regex assist for
    /// the agent-isms Boss-construct sub-rule, since a reviewer once reasoned
    /// itself out of flagging a bare T<n> despite the rubric text alone)
    /// renders as a forced-disposition block naming each candidate's id and
    /// location when the caller-supplied context carries hits, and is absent
    /// entirely when there are none.
    #[test]
    fn boss_construct_sweep_block_renders_when_context_has_hits() {
        let ctx = PrReviewContext {
            pr_number: 942,
            base_sha: "base".to_owned(),
            head_sha: "head".to_owned(),
            changed_files: vec!["crates/rec_engine/src/lib.rs".to_owned()],
            diff_content: None,
            last_reviewed_sha: None,
            remediation_review: None,
            broken_main_test_exception: None,
            supersession_flags: Vec::new(),
            merged_parent_deletions: Vec::new(),
            boss_construct_refs: vec![
                "`T339` at crates/rec_engine/src/lib.rs:42 — \"originally chose not to serialize this\"".to_owned(),
                "`T191` at PR description — \"see T191 for background\"".to_owned(),
            ],
        };
        let prompt = render_reviewer_initial_prompt(
            "Reverse a prior serialization choice",
            "Reverses an earlier decision.",
            "https://github.com/org/repo/pull/942",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            Some(&ctx),
            "org/repo",
        );
        assert!(
            prompt.contains("Boss work-item id sweep (engine-computed)"),
            "prompt must carry the engine-computed sweep block when hits are present"
        );
        assert!(prompt.contains("`T339` at crates/rec_engine/src/lib.rs:42"));
        assert!(prompt.contains("`T191` at PR description"));
        assert!(
            prompt.contains("you must either flag it as a finding or state why it is not one"),
            "each candidate must force an explicit disposition"
        );
    }

    #[test]
    fn boss_construct_sweep_block_absent_when_context_has_no_hits() {
        let ctx = PrReviewContext {
            pr_number: 1,
            base_sha: "b".to_owned(),
            head_sha: "h".to_owned(),
            changed_files: vec!["src/lib.rs".to_owned()],
            diff_content: None,
            last_reviewed_sha: None,
            remediation_review: None,
            broken_main_test_exception: None,
            supersession_flags: Vec::new(),
            merged_parent_deletions: Vec::new(),
            boss_construct_refs: Vec::new(),
        };
        let prompt = render_reviewer_initial_prompt(
            "Add a feature",
            "Implement it.",
            "https://github.com/org/repo/pull/1",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            Some(&ctx),
            "org/repo",
        );
        assert!(!prompt.contains("Boss work-item id sweep (engine-computed)"));
    }

    /// Operator directive 2026-07-15: manual/interactive verification a
    /// headless worker cannot perform (live GUI runs, "spawn real workers
    /// and watch the app", screenshot-based checks) must be carved out of
    /// the deferred-scope hygiene dimension — a reviewer must NOT demand a
    /// `[deferred-scope]` marker, and must NOT demand the verification be
    /// performed, for that category of deferral. This is the acceptance
    /// fixture from spinyfin/mono PR #1994: a prose "## Deferred" /
    /// "Validation" section deferring "live end-to-end GUI verification ...
    /// not runnable in this headless worker" must not, per the rubric, be
    /// flagged the way PR #1994's review flagged it.
    #[test]
    fn code_scope_prompt_exempts_infeasible_manual_verification_from_deferred_scope() {
        let fixture_task_description = "Fix the 9th-dispatch spillover bug in the Lower Decks tab.\n\n\
            ## Deferred\n\
            Live end-to-end GUI verification of the 9th-dispatch spillover fix — \
            not runnable in this headless worker; needs an interactive macOS \
            session with a display.\n";
        let prompt = render_reviewer_initial_prompt(
            "Fix 9th-dispatch spillover",
            fixture_task_description,
            "https://github.com/spinyfin/mono/pull/1994",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            None,
            "spinyfin/mono",
        );
        assert!(
            prompt.contains("manual/interactive verification a"),
            "rubric must carve out an exception for manual/interactive verification a headless worker cannot perform"
        );
        assert!(
            prompt.contains("do NOT raise a `deferred_scope` finding"),
            "rubric must explicitly instruct the reviewer not to raise a deferred_scope finding for this category"
        );
        assert!(
            prompt.contains("live GUI runs"),
            "exception must name live GUI runs as an example of infeasible manual verification"
        );
        assert!(
            prompt.contains("spawn real workers and watch the app"),
            "exception must name the 'spawn real workers and watch the app' phrasing from the triggering finding"
        );
        assert!(
            prompt.contains("screenshot-based"),
            "exception must name screenshot-based checks as an example"
        );
        assert!(
            prompt.contains("acceptable and expected"),
            "rubric must state a prose Deferred/Validation note for this category is acceptable and expected"
        );
        assert!(
            prompt.contains("narrow") && prompt.contains("spinyfin/mono#1968"),
            "exception must stay narrow and reaffirm it does not weaken the spinyfin/mono#1968 lesson"
        );
        assert!(
            prompt.contains(fixture_task_description),
            "the fixture PR body/task description must be embedded in the prompt for the reviewer to inspect"
        );
    }

    /// When `last_reviewed_sha` is set (a revision pushed after a prior
    /// review pass), the prompt must tell the reviewer to prioritise the
    /// delta AND explicitly override diff-only scoping for whole-PR-state
    /// defects — the motivating rec_engine duplication incident.
    #[test]
    fn revision_triggered_prompt_includes_delta_and_whole_pr_guidance() {
        let ctx = PrReviewContext {
            pr_number: 737,
            base_sha: "base000".to_owned(),
            head_sha: "head999".to_owned(),
            changed_files: vec!["crates/rec_engine/src/lib.rs".to_owned()],
            diff_content: None,
            last_reviewed_sha: Some("sha_reviewed_at_1843".to_owned()),
            remediation_review: None,
            broken_main_test_exception: None,
            supersession_flags: Vec::new(),
            merged_parent_deletions: Vec::new(),
            boss_construct_refs: Vec::new(),
        };
        let prompt = render_reviewer_initial_prompt(
            "Extract rec_engine into its own crate",
            "Follow-up revision after the first review pass.",
            "https://github.com/org/repo/pull/737",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            Some(&ctx),
            "org/repo",
        );
        assert!(
            prompt.contains("Reviewing a revision"),
            "prompt must call out that this is a revision-triggered re-review"
        );
        assert!(
            prompt.contains("sha_reviewed_at_1843"),
            "prompt must embed the previously-reviewed head SHA"
        );
        assert!(
            prompt.contains("Prioritise the delta"),
            "prompt must instruct the reviewer to prioritise the delta since the last review"
        );
        assert!(
            prompt.contains("Do not scope your review to a diff-only view"),
            "prompt must explicitly override diff-only scoping for whole-PR-state defects"
        );
        assert!(
            prompt.contains("two complete copies"),
            "prompt must state the whole-PR duplication consideration (motivating incident)"
        );
    }

    /// A first review (no prior pass) must NOT show the revision-context
    /// section — it would be misleading noise on a PR that has never been
    /// reviewed before.
    #[test]
    fn first_review_prompt_omits_revision_context_section() {
        let ctx = PrReviewContext {
            pr_number: 42,
            base_sha: "base000".to_owned(),
            head_sha: "head111".to_owned(),
            changed_files: vec!["src/lib.rs".to_owned()],
            diff_content: None,
            last_reviewed_sha: None,
            remediation_review: None,
            broken_main_test_exception: None,
            supersession_flags: Vec::new(),
            merged_parent_deletions: Vec::new(),
            boss_construct_refs: Vec::new(),
        };
        let prompt = render_reviewer_initial_prompt(
            "Add a feature",
            "Implement the new feature.",
            "https://github.com/org/repo/pull/42",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            Some(&ctx),
            "org/repo",
        );
        assert!(
            !prompt.contains("Reviewing a revision"),
            "first review must not carry revision-context framing"
        );
    }

    #[test]
    fn docs_only_scope_prompt_contains_docs_rubric_and_no_code_rubric() {
        let prompt = render_reviewer_initial_prompt(
            "Add design doc",
            "Write a design doc for feature X.",
            "https://github.com/org/repo/pull/100",
            "/tmp/bwo/exec.json",
            ReviewScope::DocsOnly,
            None,
            "org/repo",
        );
        assert!(prompt.contains("docs-only PR"));
        assert!(prompt.contains("light rubric"));
        assert!(prompt.contains("Internal consistency"));
        assert!(prompt.contains("Required-sections check"));
        assert!(prompt.contains("Task footprint plausibility"));
        assert!(prompt.contains("Inspect the referenced code and callers"));
        assert!(prompt.contains("1,500 changed lines"));
        assert!(
            prompt.contains(&format!(
                "{} files, or 1,500 changed lines",
                boss_protocol::PR_FILE_TARGET
            )),
            "docs-only rubric must name the file target derived from boss_protocol::PR_FILE_TARGET"
        );
        assert!(prompt.contains("the target repo documents"));
        assert!(prompt.contains("accepted by automatic footprint validation"));
        assert!(prompt.contains("boss task create"));
        assert!(prompt.contains("BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: <what moved>"));
        // Code rubric must NOT appear in docs-only prompt.
        assert!(!prompt.contains("code PR"));
        assert!(!prompt.contains("T793"));
    }

    #[test]
    fn reviewer_initial_prompt_states_speed_balance() {
        let prompt = render_reviewer_initial_prompt(
            "T",
            "D",
            "https://github.com/pr/1",
            "/tmp/bwo/exec.json",
            ReviewScope::Code,
            None,
            "org/repo",
        );
        assert!(prompt.contains("fast, high-signal"));
        assert!(prompt.contains("scrutiny budget"));
    }

    #[test]
    fn reviewer_initial_prompt_directs_write_to_artifact_path() {
        let prompt = render_reviewer_initial_prompt(
            "T",
            "D",
            "https://github.com/pr/1",
            "/var/tmp/boss-worker-output/exec_abc_1.json",
            ReviewScope::Code,
            None,
            "org/repo",
        );
        // The artifact path is embedded verbatim as the primary output target.
        assert!(
            prompt.contains("/var/tmp/boss-worker-output/exec_abc_1.json"),
            "prompt must embed the literal artifact path"
        );
        assert!(
            prompt.contains("$BOSS_STRUCTURED_OUTPUT"),
            "prompt must reference the env var fallback"
        );
        assert!(
            !prompt.contains("`Write` tool"),
            "prompt must stay driver-agnostic: not every worker driver has a Write tool"
        );
        // Fenced JSON is kept as a transitional fallback, not the primary.
        assert!(
            prompt.contains("fallback"),
            "prompt must describe the fenced-JSON fallback"
        );
    }

    /// A representative origin for tests: short id and PR number are built
    /// from data at the call site (never a literal short-id string) so
    /// nothing here reads as a hardcoded work-item reference.
    fn test_origin() -> ReviewOrigin {
        ReviewOrigin { pr_number: Some(5) }
    }

    #[test]
    fn below_bar_comment_lists_every_finding_and_says_no_revision_started() {
        let findings = [
            ReviewFinding::builder()
                .severity(ReviewFindingSeverity::Low)
                .category(ReviewFindingCategory::AgentIsms)
                .file("src/main.rs")
                .location("fn handle")
                .title("Narrating comment")
                .detail("The comment recounts history.\nRewrite it.")
                .confidence(ReviewFindingConfidence::High)
                .build(),
            ReviewFinding::builder()
                .severity(ReviewFindingSeverity::Low)
                .category(ReviewFindingCategory::Duplication)
                .file("src/other.rs")
                .title("Copied helper")
                .detail("Reuse the shared helper.")
                .confidence(ReviewFindingConfidence::Medium)
                .build(),
        ];
        let refs: Vec<&ReviewFinding> = findings.iter().collect();
        let comment = render_below_bar_comment(&refs, "abc123", AlwaysOnCategoryBar::MediumOrAbove);
        assert!(comment.contains("2 low-severity finding(s)"), "{comment}");
        assert!(comment.contains("`abc123`"), "{comment}");
        assert!(comment.contains("no revision was started"), "{comment}");
        assert!(
            comment.contains("**[low] Narrating comment** — `src/main.rs` (fn handle), agent_isms: The comment recounts history. Rewrite it."),
            "{comment}"
        );
        assert!(
            comment.contains("**[low] Copied helper** — `src/other.rs`, duplication: Reuse the shared helper."),
            "{comment}"
        );
        // One comment: no per-finding headings that would read as separate posts.
        assert_eq!(comment.matches("\n- ").count(), 2);

        let high = render_below_bar_comment(&refs, "abc123", AlwaysOnCategoryBar::HighOrAbove);
        assert!(
            high.contains("Only high or critical findings start a revision"),
            "{high}"
        );

        let no_head = render_below_bar_comment(&refs, "", AlwaysOnCategoryBar::MediumOrAbove);
        assert!(!no_head.contains("`` "), "{no_head}");
        assert!(no_head.starts_with("Automated review found 2"), "{no_head}");
    }

    #[test]
    fn render_revision_instructions_contains_title_and_detail() {
        let result = ReviewResult {
            pr_url: "https://github.com/org/repo/pull/5".to_owned(),
            head_sha: String::new(),
            summary: "One bug found.".to_owned(),
            revision_warranted: true,
            findings: vec![
                ReviewFinding::builder()
                    .severity(ReviewFindingSeverity::High)
                    .category(ReviewFindingCategory::Correctness)
                    .file("src/main.rs")
                    .location("fn handle, ~L42")
                    .title("Null pointer dereference")
                    .detail("The handle function dereferences without a null check; add a guard.")
                    .confidence(ReviewFindingConfidence::High)
                    .build(),
            ],
            regression_check: RegressionCheck {
                performed: true,
                suspected_deletions: vec![],
            },
        };
        let instructions = render_revision_instructions(&result, test_origin());
        assert!(instructions.contains("Null pointer dereference"));
        assert!(instructions.contains("src/main.rs"));
        assert!(instructions.contains("fn handle, ~L42"));
        assert!(instructions.contains("add a guard"));
        assert!(instructions.contains("One bug found."));
        assert!(instructions.contains("high")); // severity
    }

    // `compose_revision_directive` step 6a in `tools/boss/engine/core/src/
    // runner/prompt.rs` decides whether to require a findings-status PR
    // comment by scanning the revision task description for a `### [<severity>]
    // <title>` heading — the exact shape this function emits below. The two
    // live in different crates with nothing else tying them together: if this
    // heading format is ever reworded, step 6 silently stops firing and no
    // test in the `core` crate would catch it. This test pins the coupling
    // from the render.rs side so a change here fails loudly.
    #[test]
    fn render_revision_instructions_finding_heading_matches_step_6a_trigger_shape() {
        let result = ReviewResult {
            pr_url: "https://github.com/org/repo/pull/5".to_owned(),
            head_sha: String::new(),
            summary: "One bug found.".to_owned(),
            revision_warranted: true,
            findings: vec![
                ReviewFinding::builder()
                    .severity(ReviewFindingSeverity::High)
                    .category(ReviewFindingCategory::Correctness)
                    .file("src/main.rs")
                    .title("Null pointer dereference")
                    .detail("Add a guard.")
                    .confidence(ReviewFindingConfidence::High)
                    .build(),
            ],
            regression_check: RegressionCheck {
                performed: true,
                suspected_deletions: vec![],
            },
        };
        let instructions = render_revision_instructions(&result, test_origin());
        assert!(
            instructions.contains("### [high] Null pointer dereference\n"),
            "finding heading must render as `### [<severity>] <title>` — this exact shape is \
             what compose_revision_directive's step 6a keys on to decide whether to require a \
             findings-status comment; if this format changes, step 6 must change with it:\n{instructions}",
        );
    }

    #[test]
    fn render_revision_instructions_opens_with_origin_before_preamble() {
        let result = ReviewResult {
            pr_url: "https://github.com/org/repo/pull/5".to_owned(),
            head_sha: String::new(),
            summary: "One bug found.".to_owned(),
            revision_warranted: true,
            findings: vec![
                ReviewFinding::builder()
                    .severity(ReviewFindingSeverity::High)
                    .category(ReviewFindingCategory::Correctness)
                    .file("src/main.rs")
                    .title("Null pointer dereference")
                    .detail("Add a guard.")
                    .confidence(ReviewFindingConfidence::High)
                    .build(),
            ],
            regression_check: RegressionCheck {
                performed: true,
                suspected_deletions: vec![],
            },
        };
        let origin = test_origin();
        let instructions = render_revision_instructions(&result, origin);
        let origin_marker = format!("PR #{}", origin.pr_number.expect("test origin has a pr_number"));
        let origin_pos = instructions
            .find(&origin_marker)
            .expect("origin PR reference must be present");
        let preamble_pos = instructions
            .find("HARD RULE: no punting")
            .expect("no-punting preamble must be present");
        assert!(
            origin_pos < preamble_pos,
            "origin must open the description before the generic no-punting preamble: {instructions}"
        );
        let instructions = render_revision_instructions(&result, ReviewOrigin { pr_number: None });
        assert!(instructions.contains("review of the reviewed PR found"));
    }

    /// The `## HARD RULE ...` heading is the structural marker the macOS
    /// app keys on to collapse the boilerplate by default. It must survive
    /// as its own heading line in BOTH description shapes the engine
    /// produces: a pre-merge revision brief (the bare rendering) and a
    /// post-merge follow-up (`render_post_merge_followup_provenance`
    /// prepended, with the origin short id stripped as
    /// `apply_review_verdict_proposal` does). The preamble must neither
    /// swallow the heading nor displace it from the start of a line.
    #[test]
    fn hard_rule_heading_line_present_in_pre_merge_and_post_merge_descriptions() {
        let result = ReviewResult {
            pr_url: "https://github.com/org/repo/pull/117".to_owned(),
            head_sha: String::new(),
            summary: "Five issues.".to_owned(),
            revision_warranted: true,
            findings: vec![
                ReviewFinding::builder()
                    .severity(ReviewFindingSeverity::Medium)
                    .category(ReviewFindingCategory::Correctness)
                    .file("src/main.rs")
                    .title("Off-by-one")
                    .detail("Fix the bound.")
                    .confidence(ReviewFindingConfidence::High)
                    .build(),
            ],
            regression_check: RegressionCheck {
                performed: true,
                suspected_deletions: vec![],
            },
        };
        let heading_line = format!("\n## {REVISION_HARD_RULE_HEADING}\n");

        let pre_merge = render_revision_instructions(&result, test_origin());
        let post_merge = {
            let mut description = render_post_merge_followup_provenance("https://github.com/org/repo/pull/117");
            description.push_str(&render_revision_instructions(&result, test_origin()));
            description
        };

        for (shape, description) in [
            ("pre-merge revision", &pre_merge),
            ("post-merge follow-up", &post_merge),
        ] {
            assert_eq!(
                description.matches(&heading_line).count(),
                1,
                "{shape} description must carry the HARD RULE heading exactly once as its own \
                 `## ` line, or the app's collapse-by-default silently stops applying:\n{description}"
            );
        }
        assert!(
            post_merge.starts_with("**Provenance:**"),
            "post-merge shape under test must actually carry the provenance preamble:\n{post_merge}"
        );
        assert!(
            post_merge.find("**Provenance:**") < post_merge.find(&heading_line),
            "the provenance preamble precedes the boilerplate heading:\n{post_merge}"
        );
    }

    #[test]
    fn titles_carry_only_the_public_pr_number() {
        let origin = test_origin();
        let pr = origin.pr_number.expect("test origin has a pr_number");
        assert_eq!(
            render_revision_title(origin, 2),
            format!("PR #{pr} review: 2 finding(s)")
        );
        assert_eq!(
            render_post_merge_followup_title(origin, 2),
            format!("Post-merge review findings: PR #{pr} review: 2 finding(s)")
        );
        assert_eq!(
            render_post_merge_followup_title(ReviewOrigin { pr_number: None }, 1),
            "Post-merge review findings: Automated PR review: 1 finding(s)"
        );
    }

    #[test]
    fn out_of_remediation_titles_use_plain_language_and_pluralise() {
        let origin = test_origin();
        let pr = origin.pr_number.expect("test origin has a pr_number");
        assert_eq!(
            render_out_of_remediation_followup_title(origin, 1),
            format!("Follow-up from PR #{pr}'s review: 1 finding that didn't block the merge")
        );
        assert_eq!(
            render_out_of_remediation_followup_title(origin, 2),
            format!("Follow-up from PR #{pr}'s review: 2 findings that didn't block the merge")
        );
        assert_eq!(
            render_out_of_remediation_followup_title(ReviewOrigin { pr_number: None }, 1),
            "Follow-up from the review: 1 finding that didn't block the merge"
        );
    }

    #[test]
    fn out_of_remediation_provenance_explains_the_automatic_fix_in_plain_language() {
        let provenance = render_out_of_remediation_followup_provenance("https://github.com/org/repo/pull/5780");
        assert!(provenance.contains("during pre-merge review of https://github.com/org/repo/pull/5780"));
        assert!(provenance.contains("after the owner asked to merge"));
        assert!(provenance.contains("Boss automatically fixed a conflict or failing CI"));
        assert!(provenance.contains("parts of the PR the fix had not changed"));
        assert!(provenance.contains("did not hold up the merge"));
        assert!(
            provenance.contains(
                "MUST state where these findings came from and link to https://github.com/org/repo/pull/5780"
            )
        );
    }

    #[test]
    fn render_revision_title_identifies_origin_without_pr_number() {
        let origin = ReviewOrigin { pr_number: None };
        let title = render_revision_title(origin, 3);
        assert!(
            title.starts_with("Automated PR review"),
            "title must fall back to the generic form: {title}"
        );
        assert!(title.contains('3'), "title must include the finding count: {title}");
        assert!(
            !title.contains("PR #"),
            "no PR number was supplied, so none should be rendered: {title}"
        );
    }

    #[test]
    fn render_revision_instructions_sorts_by_severity() {
        let result = ReviewResult {
            pr_url: String::new(),
            head_sha: String::new(),
            summary: String::new(),
            revision_warranted: true,
            findings: vec![
                ReviewFinding::builder()
                    .severity(ReviewFindingSeverity::Low)
                    .category(ReviewFindingCategory::Readability)
                    .file("a.rs")
                    .title("Low finding")
                    .detail("minor")
                    .confidence(ReviewFindingConfidence::Low)
                    .build(),
                ReviewFinding::builder()
                    .severity(ReviewFindingSeverity::Critical)
                    .category(ReviewFindingCategory::Correctness)
                    .file("b.rs")
                    .title("Critical finding")
                    .detail("urgent")
                    .confidence(ReviewFindingConfidence::High)
                    .build(),
            ],
            regression_check: RegressionCheck {
                performed: true,
                suspected_deletions: vec![],
            },
        };
        let instructions = render_revision_instructions(&result, test_origin());
        let critical_pos = instructions.find("Critical finding").expect("present");
        let low_pos = instructions.find("Low finding").expect("present");
        assert!(critical_pos < low_pos, "critical must appear before low");
    }

    #[test]
    fn render_revision_instructions_forbids_punt_patterns() {
        let result = ReviewResult {
            pr_url: "https://github.com/org/repo/pull/5".to_owned(),
            head_sha: String::new(),
            summary: "A finding.".to_owned(),
            revision_warranted: true,
            findings: vec![
                ReviewFinding::builder()
                    .severity(ReviewFindingSeverity::Medium)
                    .category(ReviewFindingCategory::Correctness)
                    .file("src/lib.rs")
                    .title("Write-only field")
                    .detail("The field is written but never read; wire the read path.")
                    .confidence(ReviewFindingConfidence::High)
                    .build(),
            ],
            regression_check: RegressionCheck {
                performed: true,
                suspected_deletions: vec![],
            },
        };
        let instructions = render_revision_instructions(&result, test_origin());
        // Anti-punt mandates must be present.
        assert!(
            instructions.contains("no punting"),
            "instructions must forbid punting: {instructions}"
        );
        assert!(
            instructions.contains("follow-up task"),
            "instructions must forbid filing a follow-up task: {instructions}"
        );
        assert!(
            instructions.contains("TODO"),
            "instructions must forbid TODO deferral: {instructions}"
        );
        assert!(
            instructions.contains("Phase N"),
            "instructions must forbid Phase N deferral: {instructions}"
        );
        assert!(
            instructions.contains("EXPLICITLY SURFACE"),
            "instructions must require explicit surfacing when a finding cannot be fixed: {instructions}"
        );
        // Rejecting a finding whose premise is false with evidence is a valid outcome,
        // recorded through the typed command rather than silently.
        assert!(
            instructions.contains("propose finding-disposition"),
            "instructions must name the finding-disposition command: {instructions}"
        );
        assert!(
            instructions.contains("rejected_premise|not_reproducible|already_handled"),
            "instructions must list the finding-disposition values: {instructions}"
        );
        assert!(
            instructions.contains("Never reject or skip\na finding silently."),
            "instructions must forbid silent rejection: {instructions}"
        );
        assert!(
            instructions.contains("confirm-or-overturn question"),
            "instructions must say when the owner confirms rejections: {instructions}"
        );
    }

    #[test]
    fn parse_revision_findings_round_trips_ids_severities_and_sources() {
        let result = ReviewResult {
            pr_url: "https://github.com/org/repo/pull/5".to_owned(),
            head_sha: String::new(),
            summary: "Summary.".to_owned(),
            revision_warranted: true,
            findings: vec![
                ReviewFinding::builder()
                    .id("f_low")
                    .sources(vec!["grok_reviewer".into()])
                    .severity(ReviewFindingSeverity::Low)
                    .category(ReviewFindingCategory::Readability)
                    .file("a.rs")
                    .title("Minor style")
                    .detail("Details mentioning **Finding id:** `f_fake` in the body.")
                    .confidence(ReviewFindingConfidence::Low)
                    .build(),
                ReviewFinding::builder()
                    .id("f_crit")
                    .sources(vec!["claude_reviewer".into(), "codex_reviewer".into()])
                    .severity(ReviewFindingSeverity::Critical)
                    .category(ReviewFindingCategory::Correctness)
                    .file("b.rs")
                    .title("Critical bug")
                    .detail("Fix it.")
                    .confidence(ReviewFindingConfidence::High)
                    .build(),
                ReviewFinding::builder()
                    .severity(ReviewFindingSeverity::High)
                    .category(ReviewFindingCategory::Tests)
                    .file("c.rs")
                    .title("Finding without id")
                    .detail("No id line rendered.")
                    .confidence(ReviewFindingConfidence::Medium)
                    .build(),
            ],
            regression_check: RegressionCheck {
                performed: true,
                suspected_deletions: vec![],
            },
        };
        let instructions = render_revision_instructions(&result, test_origin());
        let parsed = parse_revision_findings(&instructions);
        assert_eq!(
            parsed,
            vec![
                ParsedRevisionFinding {
                    id: "f_crit".into(),
                    severity: ReviewFindingSeverity::Critical,
                    sources: vec!["claude_reviewer".into(), "codex_reviewer".into()],
                    title: "Critical bug".into(),
                    detail: "Fix it.".into(),
                    file: "b.rs".into(),
                    required_resolution: None,
                    resolution_rationale: None,
                },
                ParsedRevisionFinding {
                    id: "f_low".into(),
                    severity: ReviewFindingSeverity::Low,
                    sources: vec!["grok_reviewer".into()],
                    title: "Minor style".into(),
                    detail: "Details mentioning **Finding id:** `f_fake` in the body.".into(),
                    file: "a.rs".into(),
                    required_resolution: None,
                    resolution_rationale: None,
                },
            ]
        );
    }

    #[test]
    fn required_resolution_round_trips_through_the_revision_description() {
        let result = ReviewResult {
            pr_url: "https://github.com/org/repo/pull/42".into(),
            head_sha: "cafebabe".into(),
            summary: "One deferral, one bug.".into(),
            revision_warranted: true,
            findings: vec![
                ReviewFinding::builder()
                    .id("C1")
                    .severity(ReviewFindingSeverity::High)
                    .category(ReviewFindingCategory::DeferredScope)
                    .file("a.rs")
                    .title("Case left without a hunk")
                    .detail("Record that it was handled elsewhere.")
                    .confidence(ReviewFindingConfidence::High)
                    .required_resolution(ReviewFindingResolution::ScopeDisposition)
                    .resolution_rationale("Already fixed\nby mono#3780")
                    .build(),
                ReviewFinding::builder()
                    .id("C2")
                    .severity(ReviewFindingSeverity::Medium)
                    .category(ReviewFindingCategory::Correctness)
                    .file("b.rs")
                    .title("Plain bug")
                    .detail("Fix it.")
                    .confidence(ReviewFindingConfidence::High)
                    .build(),
            ],
            regression_check: RegressionCheck {
                performed: true,
                suspected_deletions: vec![],
            },
        };
        let instructions = render_revision_instructions(&result, test_origin());
        assert!(
            instructions.contains("**Required resolution:** `scope_disposition`"),
            "{instructions}"
        );
        let parsed = parse_revision_findings(&instructions);
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed[0].required_resolution,
            Some(ReviewFindingResolution::ScopeDisposition)
        );
        assert_eq!(
            parsed[0].resolution_rationale.as_deref(),
            Some("Already fixed by mono#3780"),
            "a multi-line rationale is kept on one line so it cannot forge another field"
        );
        assert_eq!(parsed[1].required_resolution, None);
        assert_eq!(parsed[1].resolution_rationale, None);
    }

    /// Acceptance fixture (chore scope, incident PR #1690): a reviewer that
    /// finds a SIXTH hand-rolled Anthropic Messages API client — reusing an
    /// existing client would have avoided it — must produce a finding whose
    /// category ("duplication") forces a revision via `passes_severity_gate`,
    /// and the rendered revision instructions must surface it with the
    /// "duplication" category label and the existing modules to reuse.
    #[test]
    fn duplication_finding_forces_revision_pr_1690_fixture() {
        let result = ReviewResult::from_json(
            &serde_json::json!({
                "pr_url": "https://github.com/spinyfin/mono/pull/1690",
                "head_sha": "deadbeef1690",
                "summary": "The PR adds a new Anthropic Messages API client for the widget \
                    detector, but the repo already has five other hand-rolled clients \
                    (planner.rs, magic_wand.rs, attentions_detector.rs, live_status.rs, \
                    pane_summary.rs) that construct the same api.anthropic.com endpoint, \
                    x-api-key header, and anthropic-version constant.",
                "revision_warranted": true,
                "findings": [
                    {
                        "severity": "medium",
                        "category": "duplication",
                        "file": "tools/boss/engine/core/src/widget_detector.rs",
                        "location": "fn call_anthropic, ~L40",
                        "title": "Sixth hand-rolled Anthropic Messages API client",
                        "detail": "This constructs a new reqwest client against \
                            https://api.anthropic.com/v1/messages with its own x-api-key \
                            and anthropic-version wiring. The repo already has five \
                            equivalents: planner.rs, magic_wand.rs, attentions_detector.rs, \
                            live_status.rs, and pane_summary.rs. Reuse one of those or \
                            extract a shared anthropic_client module instead of adding a sixth.",
                        "confidence": "high"
                    }
                ],
                "regression_check": {"performed": true, "suspected_deletions": []}
            })
            .to_string(),
        )
        .expect("fixture ReviewResult must parse");

        assert!(
            passes_severity_gate(&result),
            "a confirmed duplication finding must force a revision (revision-required, not advisory)"
        );

        let instructions = render_revision_instructions(&result, test_origin());
        assert!(
            instructions.contains("duplication"),
            "instructions must label the duplication category"
        );
        assert!(
            instructions.contains("Sixth hand-rolled Anthropic Messages API client"),
            "instructions must include the finding title"
        );
        assert!(
            instructions.contains("planner.rs") && instructions.contains("magic_wand.rs"),
            "instructions must name the existing modules to reuse"
        );
    }

    #[test]
    fn code_rubric_includes_runtime_kill_switch_rule_and_docs_rubric_omits_it() {
        let code_prompt = render_reviewer_initial_prompt(
            "Add poller",
            "Poll GitHub more often.",
            "https://github.com/org/repo/pull/99",
            "/tmp/out.json",
            ReviewScope::Code,
            None,
            "org/repo",
        );
        assert!(code_prompt.contains("Runtime kill switches"));
        assert!(
            code_prompt
                .contains("applies only to changes to the Boss engine that could break or degrade Boss in production")
        );
        assert!(code_prompt.contains("`high`-severity finding"));
        assert!(code_prompt.contains("`medium`-severity finding"));

        let docs_prompt = render_reviewer_initial_prompt(
            "Update docs",
            "Edit README.",
            "https://github.com/org/repo/pull/100",
            "/tmp/out.json",
            ReviewScope::DocsOnly,
            None,
            "org/repo",
        );
        assert!(!docs_prompt.contains("Runtime kill switches"));
    }
}
