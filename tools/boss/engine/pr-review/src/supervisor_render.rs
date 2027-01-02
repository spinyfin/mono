//! Prompt and rules-file rendering for the supervisor worker: the
//! consolidating role that reads every reported leaf review for one batch and
//! produces a single [`crate::supervisor_types::SupervisorVerdict`].

use crate::brief::ReviewBriefPacket;
use crate::render::ReviewerReportDestination;
use crate::supervisor_types::SupervisorSourceRole;
use crate::types::ReviewerReport;

/// One leaf's accepted report, paired with which leaf produced it. The
/// supervisor prompt embeds these directly so it never has to re-fetch them
/// itself.
#[derive(Debug, Clone)]
pub struct SupervisorReportInput {
    pub role: SupervisorSourceRole,
    pub report: ReviewerReport,
}

/// Render the CLAUDE.md for a supervisor worker.
///
/// A supervisor shares the leaf reviewer's read-only posture (design §9):
/// it may read the PR diff and workspace files — needed to independently
/// adjudicate a contradiction between leaves — but must never write, push,
/// or post to GitHub. The one permitted write is its consolidated verdict,
/// submitted via `boss propose review-verdict`.
///
/// See [`crate::render::render_review_worker_claude_md`] for the shared body
/// (read-only mandate, `gh --repo` note, workspace section, read-only VCS
/// section) and the rationale behind its shape — notably why the VCS section
/// always passes `-R {workspace_path}` explicitly.
pub fn render_supervisor_claude_md(
    lease_id: &str,
    workspace_path: &str,
    absolute_paths: &str,
    boundaries_and_coordinator: &str,
) -> String {
    crate::render::render_review_worker_claude_md(
        crate::render::ReviewWorkerRoleRules {
            role_heading: "supervisor",
            intro: "You are running inside a Boss-managed **review supervisor** session. \
                    The engine spawned you in a leased cube workspace checked out to the \
                    PR head, after at least two independent reviewers reported \
                    on this PR.",
            last_forbidden_bullet: "Running `cube pr create`/`cube pr update` or any Boss PR helper —\n\
               this does NOT include the `\"$BOSS_BIN\" propose review-verdict` call named\n\
               in your task prompt, which is not a Boss PR helper: it records\n\
               your consolidated verdict, it does not touch the PR.",
            permitted_write_section: "**The one permitted write** is the `\"$BOSS_BIN\" propose review-verdict`\n\
             call your task prompt names. Write your verdict JSON to the body\n\
             file it names, then run exactly that one `\"$BOSS_BIN\" propose` call to\n\
             submit it. That call is a local call to the engine control socket,\n\
             not a write to the PR or repo, so it does not violate the\n\
             read-only mandate. Do not write anywhere else.\n\
             \n\
             You MAY read the checked-out workspace to independently verify a\n\
             claim two leaves disagree about (e.g. whether a check was actually\n\
             removed, or moved) — that is exactly what the read-only mandate\n\
             still permits: reading, never changing.\n\
             \n\
             Your feedback stays inside Boss — it is never posted to GitHub.\n\
             \n",
            workspace_extra: "",
        },
        lease_id,
        workspace_path,
        absolute_paths,
        boundaries_and_coordinator,
    )
}

/// Render one leaf report as a labeled, embedded JSON block for the
/// supervisor prompt.
///
/// Finding ids are persisted by the engine when a report is accepted.
/// Render them unchanged; historical reports must not acquire invented ids.
fn render_leaf_report_block(input: &SupervisorReportInput) -> String {
    let findings_json = serde_json::to_string_pretty(&input.report.findings).unwrap_or_else(|_| "[]".to_owned());
    format!(
        "### {role} reviewer\n\
         \n\
         **Summary:** {summary}\n\
         \n\
         **Coverage:** inspected {inspected} file(s); omitted {omitted} file(s); \
         limitations: {limitations}\n\
         \n\
         **Findings:**\n\
         \n\
         ```json\n\
         {findings_json}\n\
         ```\n\
         \n",
        role = input.role,
        summary = input.report.summary,
        inspected = input.report.coverage.files_inspected.len(),
        omitted = input.report.coverage.files_omitted.len(),
        limitations = if input.report.coverage.limitations.is_empty() {
            "none reported".to_owned()
        } else {
            input.report.coverage.limitations.join("; ")
        },
        findings_json = findings_json,
    )
}

/// Compose the initial prompt for a supervisor batch member.
///
/// `reports` holds every leaf report the engine accepted for this batch — at
/// least two (a batch is never dispatched to a supervisor with fewer).
/// `configured_roles` comes from persisted membership, including Grok for
/// legacy batches. A configured leaf that exhausted its retry is named
/// explicitly so the supervisor does not read silence as a clean report.
pub fn render_supervisor_initial_prompt(
    brief: &ReviewBriefPacket,
    destination: &ReviewerReportDestination,
    reports: &[SupervisorReportInput],
    configured_roles: &[SupervisorSourceRole],
    repo_slug: &str,
) -> String {
    render_supervisor_initial_prompt_with_remediation(
        brief,
        destination,
        reports,
        configured_roles,
        repo_slug,
        None,
        None,
    )
}

/// Like [`render_supervisor_initial_prompt`], optionally scoping consolidation
/// to an automatic merge-flow remediation diff when a standing merge request is
/// active.
pub fn render_supervisor_initial_prompt_with_remediation(
    brief: &ReviewBriefPacket,
    destination: &ReviewerReportDestination,
    reports: &[SupervisorReportInput],
    configured_roles: &[SupervisorSourceRole],
    repo_slug: &str,
    remediation_review: Option<&crate::types::RemediationReviewContext>,
    broken_main_exception: Option<&crate::types::BrokenMainTestExceptionContext>,
) -> String {
    let reported_roles: Vec<SupervisorSourceRole> = reports.iter().map(|r| r.role).collect();
    let missing_roles: Vec<&'static str> = configured_roles
        .iter()
        .copied()
        .filter(|role| !reported_roles.contains(role))
        .map(SupervisorSourceRole::as_str)
        .collect();
    let allowed_roles = reported_roles
        .iter()
        .map(|role| format!("`{role}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let missing_block = if missing_roles.is_empty() {
        String::new()
    } else {
        format!(
            "**Missing reviewer(s):** {} did not report (exhausted its retry without \
             submitting). Treat this as \"no data from that reviewer\", never as \"that \
             reviewer found nothing\" — do not lower confidence on a finding just because \
             it lacks a source you never actually had.\n\n",
            missing_roles.join(", "),
        )
    };

    let leaf_reports_block = reports
        .iter()
        .map(render_leaf_report_block)
        .collect::<Vec<_>>()
        .join("");

    let verdict_submission_block =
        crate::blocks::render_verdict_submission_block(&destination.batch_id, &destination.body_path);
    let brief_block = crate::brief::render_brief_packet_block(brief);
    let brief_conformance = crate::brief::render_brief_conformance_rubric();
    let repo_rule_precedence = crate::blocks::REPO_RULE_PRECEDENCE_GUIDANCE;
    let supervisor_repo_rule_drop = crate::blocks::SUPERVISOR_REPO_RULE_DROP_GUIDANCE;
    let remediation_scope_block = remediation_review
        .map(crate::delta_render::render_supervisor_remediation_scope_block)
        .unwrap_or_default();
    let independent_exception_block = if remediation_review.is_none() {
        broken_main_exception
            .map(|exc| {
                crate::delta_render::render_broken_main_test_exception_block_for_role(
                    exc,
                    crate::delta_render::BrokenMainPromptRole::Verdict,
                )
            })
            .unwrap_or_default()
    } else {
        String::new()
    };
    let broken_main_schema_tail = if broken_main_exception.is_some()
        || remediation_review.is_some_and(|r| r.broken_main_test_exception.is_some())
    {
        ",\n  \"broken_main_test_fix_approved\": false"
    } else {
        ""
    };

    format!(
        "# PR review consolidation\n\
         \n\
         You are the consolidating supervisor for an automated PR review. \
         {count} independent leaf reviewer(s) have already inspected this PR \
         and reported their raw findings, reproduced below. Your ONLY job is \
         to read them, reconcile them, and produce a single structured \
         `SupervisorVerdict` JSON. You MUST NOT change the PR in any way: no \
         commits, no pushes, no `gh` writes, no edits to repo files or \
         branches, no comments on GitHub.\n\
         \n\
         ## `gh` requires `--repo` in this workspace\n\
         \n\
         This repo is `{repo_slug}`. Pass `--repo {repo_slug}` on every `gh` \
         command.\n\
         \n\
         ## PR under review\n\
         \n\
         {brief_block}\
         **PR:** {pr_url}\n\
         \n\
         {remediation_scope_block}{independent_exception_block}\
         {brief_conformance}\
         {repo_rule_precedence}\
         {supervisor_repo_rule_drop}\
         Do not drop a leaf's brief-conformance / missing-deliverable / \
         unresolved-input finding during consolidation — those are blocking, \
         the same class as a correctness bug — except when that finding would \
         require the worker to violate a repo rule; then drop it (see **Repo \
         rules take precedence**).\n\
         \n\
         {required_changes_guidance}\
         {missing_block}\
         ## Leaf reviewer reports\n\
         \n\
         {leaf_reports_block}\
         ## Your job\n\
         \n\
         1. **Semantic dedup with source attribution.** Independent leaves \
            often flag the same underlying defect in different words. Merge \
            those into ONE consolidated finding and cite, in `sources`, the \
            `id` of every leaf finding you merged into it (the `claude-1`, \
            `codex-2` style ids on the leaf findings above). Give each \
            consolidated finding its own unique `id` (`C1`, `C2`, ...). Do \
            not emit near-duplicate findings as separate entries just because \
            the wording differs — a defect two reviewers independently found \
            is stronger signal than one, and that only shows up if you \
            actually merge them.\n\
         1a. **Account for every leaf finding.** Each leaf finding id must \
            appear either in some consolidated finding's `sources` or in \
            `rejected` as `{{\"leaf_finding_id\": ..., \"reason\": ...}}` — \
            state why you dropped it (e.g. you re-read the file and the claim \
            did not hold). Omitting a leaf finding is not allowed: the engine \
            rejects a verdict that leaves any leaf finding unaccounted for, \
            cites an id that no leaf reported, or reuses an id, and you must \
            correct and resubmit.\n\
         1b. **Keep every required change.** A consolidated finding carries \
            every required change of every leaf finding merged into it, \
            including one a leaf only mentioned in passing in `problem` or \
            `suggested_fix`. Merge only true duplicates. List them as \
            **Required changes** above says.\n\
         2. **Contradiction handling.** When leaves disagree about the same \
            file or claim (one says a check was removed, another says it \
            moved; one calls something a regression, another disputes it), \
            do not silently pick a side. Record it as a `contradictions` \
            entry naming every position. Where you can settle it — re-read \
            the actual file at the PR head, which your workspace has \
            checked out — do so and record what you found in `resolution`. \
            Where you genuinely cannot settle it, say so and leave \
            `resolved_in_favor_of` unset rather than guessing.\n\
         3. **Independent judgment, not a vote.** A finding raised by only \
            one leaf can still be correct — do not discard it for lacking \
            corroboration. Conversely, corroboration from multiple leaves \
            does not make a weak finding strong; use your own judgment on \
            the merits, the same high bar a single reviewer would apply.\n\
         4. **`revision_warranted`.** Set to `true` when at least one \
            consolidated finding is `critical`/`high` severity, or any \
            finding is `category: \"regression\"`, `\"duplication\"`, \
            `\"deferred_scope\"`, or `\"agent_isms\"`, at medium severity \
            or above on automatic pre-merge reviews; lower findings are \
            posted as a comment. Explicit manual and post-merge reviews \
            use separate gates. Rate severity by real impact.\n\
         4a. **Runtime kill-switch rule.** Applies only to changes to the Boss \
            engine that could break or degrade Boss in production (skip for \
            other repositories and non-engine tools). A potentially breaking \
            Boss engine behaviour change with no runtime kill switch \
            (blocking/gating/rerouting/refusing work, quota/limit enforcement, \
            admission control, routing changes, new or changed \
            external-service/GitHub calls or polling/sweeps/watchers, new \
            background/periodic activity, or merge/review/CI/dispatch flow \
            changes) is a `high`-severity finding. A kill-switch flag defaulted \
            off for an ordinary improvement (not a gated trial, not explicitly \
            dark-launched in the brief) is a `medium`-severity finding.\n\
         5. {scope_gate_guidance}\n\
         \n\
         6. {scope_disposition_guidance}\n\
         \n\
         {verdict_submission_block}\
         \n\
         Schema:\n\
         \n\
         ```jsonc\n\
         {{\n\
           \"batch_id\": \"{batch_id}\",\n\
           \"pr_url\": \"{pr_url}\",\n\
           \"target_sha\": \"{target_sha}\",\n\
           \"phase\": \"{phase}\",\n\
           \"summary\": \"<one-paragraph overall assessment, written for a human who will not read the leaf reports>\",\n\
           \"revision_warranted\": true,\n\
           \"findings\": [\n\
             {{\n\
               \"id\": \"C1\",\n\
               \"severity\": \"critical | high | medium | low\",\n\
               \"category\": \"correctness | regression | architecture | readability | tests | edgecase | duplication | deferred_scope | agent_isms\",\n\
               \"confidence\": \"high | medium | low\",\n\
               \"file\": \"path/to/file.rs\",\n\
               \"location\": \"fn foo, ~L42\",\n\
               \"title\": \"<short scannable title>\",\n\
               \"detail\": \"<your consolidated description + what to change>\",\n\
               \"sources\": [\"{example_first}-1\", \"{example_second}-1\"]\n\
               // add \"required_changes\": [\"<change>\", \"<change>\"] only when the finding needs two or more changes\n\
               // set `scope_expanding`: true and `scope_reason`: \"A+C\" only for A–D scope-expanding fixes\n\
               // set `required_resolution`: \"scope_disposition\" and `resolution_rationale` only when the finding accepts a recorded disposition instead of a code change\n\
             }}\n\
           ],\n\
           \"rejected\": [\n\
             {{ \"leaf_finding_id\": \"{example_first}-2\", \"reason\": \"<why this leaf finding was dropped>\" }}\n\
           ],\n\
           \"contradictions\": [\n\
             {{\n\
               \"file\": \"path/to/file.rs\",\n\
               \"location\": \"fn foo, ~L42\",\n\
               \"description\": \"<what the leaves disagree about>\",\n\
               \"positions\": [\n\
                 {{ \"role\": \"{example_first}\", \"claim\": \"<what this leaf claimed>\" }},\n\
                 {{ \"role\": \"{example_second}\", \"claim\": \"<what this leaf claimed>\" }}\n\
               ],\n\
               \"resolution\": \"<how you resolved it and why>\",\n\
               \"resolved_in_favor_of\": \"{example_second}\"\n\
             }}\n\
           ]{broken_main_schema_tail}\n\
         }}\n\
         ```\n\
         \n\
         When a leaf's `problem` begins with a `New evidence:` block, copy that block verbatim to the start of the consolidated `detail` for that finding.\n\
         Preserve the label and evidence body when merging findings.\n\
         `findings` may be empty only if every leaf finding was rejected (or every leaf report was\n\
         clean). `rejected` may be empty when every leaf finding was merged into a consolidated\n\
         finding. `contradictions` may be empty when nothing conflicted. Omit `location` when it\n\
         does not apply, and omit `resolved_in_favor_of` when the disagreement is genuinely\n\
         unresolved. Omit `scope_expanding` and `scope_reason` unless the finding is scope-expanding\n\
         under A–D; when it is, both are required and `scope_reason` is unique letters A–D joined by\n\
         `+`. Entries in `sources` and `rejected[].leaf_finding_id` must be leaf finding ids\n\
         exactly as shown above; `role` in `positions`/`resolved_in_favor_of` must cite a\n\
         reported role: {allowed_roles} — never `\"supervisor\"`.\n",
        count = reports.len(),
        example_first = reported_roles.first().copied().unwrap_or(SupervisorSourceRole::Claude),
        example_second = reported_roles.get(1).copied().unwrap_or(SupervisorSourceRole::Codex),
        scope_gate_guidance = crate::scope_gate_prompt::SCOPE_GATE_GUIDANCE,
        scope_disposition_guidance = crate::scope_gate_prompt::SCOPE_DISPOSITION_GUIDANCE,
        repo_slug = repo_slug,
        brief_block = brief_block,
        brief_conformance = brief_conformance,
        repo_rule_precedence = repo_rule_precedence,
        required_changes_guidance = crate::blocks::REQUIRED_CHANGES_GUIDANCE,
        supervisor_repo_rule_drop = supervisor_repo_rule_drop,
        pr_url = destination.pr_url,
        missing_block = missing_block,
        leaf_reports_block = leaf_reports_block,
        verdict_submission_block = verdict_submission_block,
        batch_id = destination.batch_id,
        target_sha = destination.target_sha,
        phase = destination.phase.as_str(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        ReviewCoverage, ReviewFindingCategory, ReviewFindingConfidence, ReviewFindingSeverity, ReviewerReportFinding,
    };

    fn render_supervisor_initial_prompt(
        task_name: &str,
        task_description: &str,
        destination: &ReviewerReportDestination,
        reports: &[SupervisorReportInput],
        repo_slug: &str,
    ) -> String {
        super::render_supervisor_initial_prompt(
            &ReviewBriefPacket::from_task(task_name, task_description),
            destination,
            reports,
            &reports.iter().map(|report| report.role).collect::<Vec<_>>(),
            repo_slug,
        )
    }

    fn sample_report(role: SupervisorSourceRole) -> SupervisorReportInput {
        SupervisorReportInput {
            role,
            report: ReviewerReport::builder()
                .batch_id("rvb_1")
                .pr_url("https://github.com/org/repo/pull/7")
                .target_sha("head_7")
                .phase(boss_protocol::ReviewBatchPhase::PreMerge)
                .summary(format!("{role} found one issue."))
                .coverage(
                    ReviewCoverage::builder()
                        .files_inspected(vec!["src/lib.rs".to_owned()])
                        .files_omitted(Vec::<String>::new())
                        .limitations(Vec::<String>::new())
                        .build(),
                )
                .findings(vec![
                    ReviewerReportFinding::builder()
                        .id(crate::leaf_finding_id(role, 1))
                        .severity(ReviewFindingSeverity::High)
                        .category(ReviewFindingCategory::Correctness)
                        .confidence(ReviewFindingConfidence::High)
                        .file("src/lib.rs")
                        .title("Unchecked index")
                        .problem("Index may be out of bounds.")
                        .impact("Panics on empty input.")
                        .suggested_fix("Bounds-check before indexing.")
                        .static_evidence("No guard before the index expression.")
                        .needs_runtime_verification(false)
                        .build(),
                ])
                .build(),
        }
    }

    #[test]
    fn rendering_a_legacy_report_does_not_backfill_finding_ids() {
        let mut input = sample_report(SupervisorSourceRole::Claude);
        input.report.findings[0].id = None;
        let rendered = render_leaf_report_block(&input);
        assert!(!rendered.contains("\"id\""), "{rendered}");
        assert!(!rendered.contains("claude-1"), "{rendered}");
    }

    #[test]
    fn supervisor_prompt_embeds_all_reports_and_submit_command() {
        let destination = ReviewerReportDestination::builder()
            .batch_id("rvb_1")
            .pr_url("https://github.com/org/repo/pull/7")
            .target_sha("head_7")
            .phase(boss_protocol::ReviewBatchPhase::PreMerge)
            .body_path("/tmp/boss-worker-output/exec_sup.verdict.json")
            .build();
        let reports = vec![
            sample_report(SupervisorSourceRole::Claude),
            sample_report(SupervisorSourceRole::Codex),
        ];
        let prompt = render_supervisor_initial_prompt(
            "Review change",
            "Inspect the implementation.",
            &destination,
            &reports,
            "org/repo",
        );
        assert!(prompt.contains("copy that block verbatim to the start of the consolidated `detail`"));
        assert!(prompt.contains("When a leaf's `problem` begins with a `New evidence:` block"));
        assert!(prompt.contains("### claude reviewer"));
        assert!(prompt.contains("### codex reviewer"));
        assert!(prompt.contains("\"$BOSS_BIN\" propose review-verdict --batch-id rvb_1 --verdict-file"));
        assert!(prompt.contains("Semantic dedup with source attribution"));
        assert!(prompt.contains("Contradiction handling"));
        // Leaf findings are shown with the engine-assigned ids the supervisor
        // must cite, and every one must be accounted for.
        assert!(prompt.contains("\"id\": \"claude-1\""));
        assert!(prompt.contains("\"id\": \"codex-1\""));
        assert!(prompt.contains("Account for every leaf finding"));
        assert!(prompt.contains("\"rejected\": ["));
        assert!(prompt.contains("Scope gate"));
        assert!(prompt.contains("**A. Change existing stored data:**"));
        assert!(prompt.contains("**B. Add a new persisted surface or integration:**"));
        assert!(prompt.contains("**C. Rest on an unverified real-world premise:**"));
        assert!(prompt.contains("**D. Be large:**"));
        assert!(prompt.contains("Example (A+C)"));
        assert!(prompt.contains("FencingTimeLive repechage-parser"));
        assert!(prompt.contains("scope_reason: \"A+C\""));
        assert!(prompt.contains("Example (B)"));
        assert!(prompt.contains("scope_reason: \"B\""));
        assert!(prompt.contains("Example (D)"));
        assert!(prompt.contains("max(300, 25% of 2,000 = 500) = 500"));
        assert!(prompt.contains("scope_reason: \"D\""));
        assert!(prompt.contains("**Required resolution.**"));
        assert!(prompt.contains("`required_resolution`: \"scope_disposition\""));
        assert!(prompt.contains("medium severity or above on automatic pre-merge reviews"));
        assert!(prompt.contains("lower findings are posted as a comment"));
        assert!(prompt.contains("Rate severity by real impact"));
        assert!(!prompt.contains("regardless of severity"));
        assert!(!prompt.contains("grok"));
        assert!(!prompt.contains("did not report"));

        let legacy_prompt = super::render_supervisor_initial_prompt(
            &ReviewBriefPacket::from_task("Review change", "Inspect the implementation."),
            &destination,
            &reports,
            &[
                SupervisorSourceRole::Claude,
                SupervisorSourceRole::Codex,
                SupervisorSourceRole::Grok,
            ],
            "org/repo",
        );
        assert!(legacy_prompt.contains("grok did not report"));
        assert!(legacy_prompt.contains("reported role: `claude`, `codex`"));

        let agy_prompt = super::render_supervisor_initial_prompt(
            &ReviewBriefPacket::from_task("Review change", "Inspect the implementation."),
            &destination,
            &reports,
            &[SupervisorSourceRole::Claude, SupervisorSourceRole::Agy],
            "org/repo",
        );
        assert!(agy_prompt.contains("agy did not report"));
        assert!(agy_prompt.contains("### claude reviewer"));
        assert!(agy_prompt.contains("### codex reviewer"));
    }

    /// Same fixture as the reviewer prompt: a brief that asks for screenshots
    /// "on the PR" must not let the supervisor keep a leaf finding that
    /// demands GitHub images. The prompt has to carry both the shared
    /// repo-rule/screenshot text and the supervisor drop rule.
    #[test]
    fn supervisor_prompt_carries_repo_rule_precedence_and_screenshot_rule() {
        let fixture_brief = "Add a screenshot of each new view in the Token Usage window to the PR.";
        let destination = ReviewerReportDestination::builder()
            .batch_id("rvb_1")
            .pr_url("https://github.com/org/repo/pull/4771")
            .target_sha("head_7")
            .phase(boss_protocol::ReviewBatchPhase::PreMerge)
            .body_path("/tmp/boss-worker-output/exec_sup.verdict.json")
            .build();
        let reports = vec![
            sample_report(SupervisorSourceRole::Claude),
            sample_report(SupervisorSourceRole::Codex),
        ];
        let prompt = render_supervisor_initial_prompt(
            "Show provider quota history",
            fixture_brief,
            &destination,
            &reports,
            "org/repo",
        );
        assert!(
            prompt.contains(fixture_brief),
            "fixture brief must be embedded:\n{prompt}"
        );
        assert!(
            prompt.contains("the repo rule wins"),
            "supervisor prompt must state repo-rule precedence:\n{prompt}"
        );
        assert!(
            prompt.contains("Screenshot evidence lives in Boss attachments"),
            "supervisor prompt must state the attach-only screenshot rule:\n{prompt}"
        );
        assert!(
            prompt.contains("Do not demand images or image URLs in the PR body"),
            "supervisor prompt must forbid demanding GitHub images:\n{prompt}"
        );
        assert!(
            prompt.contains("say so as a coverage limitation"),
            "supervisor prompt must treat unseen attachments as a limitation:\n{prompt}"
        );
        assert!(
            prompt.contains("Drop any leaf finding that contradicts a repo rule"),
            "supervisor must be told to drop findings that contradict a repo rule:\n{prompt}"
        );
        assert!(
            prompt.contains("cited repo rule is not re-raised"),
            "supervisor must not re-raise a worker's cited-rule rejection:\n{prompt}"
        );
        assert!(
            prompt.contains("except when that finding would"),
            "brief-conformance findings that violate a repo rule must be droppable:\n{prompt}"
        );
    }

    #[test]
    fn supervisor_prompt_omits_missing_block_when_all_three_reported() {
        let destination = ReviewerReportDestination::builder()
            .batch_id("rvb_1")
            .pr_url("https://github.com/org/repo/pull/7")
            .target_sha("head_7")
            .phase(boss_protocol::ReviewBatchPhase::PreMerge)
            .body_path("/tmp/boss-worker-output/exec_sup.verdict.json")
            .build();
        let reports = vec![
            sample_report(SupervisorSourceRole::Claude),
            sample_report(SupervisorSourceRole::Codex),
            sample_report(SupervisorSourceRole::Grok),
        ];
        let prompt = render_supervisor_initial_prompt(
            "Review change",
            "Inspect the implementation.",
            &destination,
            &reports,
            "org/repo",
        );
        assert!(!prompt.contains("did not report"));
        assert!(prompt.contains("### grok reviewer"));
        assert!(prompt.contains("reported role: `claude`, `codex`, `grok`"));
    }

    #[test]
    fn supervisor_prompt_renders_an_agy_leaf_report() {
        let destination = ReviewerReportDestination::builder()
            .batch_id("rvb_1")
            .pr_url("https://github.com/org/repo/pull/7")
            .target_sha("head_7")
            .phase(boss_protocol::ReviewBatchPhase::PreMerge)
            .body_path("/tmp/boss-worker-output/exec_sup.verdict.json")
            .build();
        let reports = vec![
            sample_report(SupervisorSourceRole::Claude),
            sample_report(SupervisorSourceRole::Agy),
        ];
        let prompt = render_supervisor_initial_prompt(
            "Review change",
            "Inspect the implementation.",
            &destination,
            &reports,
            "org/repo",
        );
        assert!(prompt.contains("### agy reviewer"));
        assert!(prompt.contains("\"id\": \"agy-1\""));
        assert!(!prompt.contains("did not report"));
    }

    #[test]
    fn supervisor_claude_md_authorizes_review_verdict_and_forbids_pr_writes() {
        let rendered = render_supervisor_claude_md("lease-1", "/tmp/ws", "", "");
        assert!(rendered.contains("\"$BOSS_BIN\" propose review-verdict"));
        assert!(rendered.contains("MUST NOT change the PR"));
        assert!(rendered.contains("jj log -R /tmp/ws"));
    }

    #[test]
    fn supervisor_prompt_includes_runtime_kill_switch_severity_rule() {
        let destination = ReviewerReportDestination::builder()
            .batch_id("rvb_1")
            .pr_url("https://github.com/org/repo/pull/7")
            .target_sha("head_7")
            .phase(boss_protocol::ReviewBatchPhase::PreMerge)
            .body_path("/tmp/boss-worker-output/exec_sup.verdict.json")
            .build();
        let reports = vec![
            sample_report(SupervisorSourceRole::Claude),
            sample_report(SupervisorSourceRole::Codex),
        ];
        let prompt = render_supervisor_initial_prompt(
            "Review change",
            "Inspect the implementation.",
            &destination,
            &reports,
            "org/repo",
        );
        assert!(prompt.contains("Runtime kill-switch rule"));
        assert!(
            prompt
                .contains("Applies only to changes to the Boss engine that could break or degrade Boss in production")
        );
        assert!(prompt.contains("`high`-severity finding"));
        assert!(prompt.contains("`medium`-severity finding"));
    }
}
