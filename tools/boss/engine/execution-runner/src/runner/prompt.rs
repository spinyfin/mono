//! Worker prompt composition: [`compose_execution_prompt`] and the directive /
//! fragment builder family (Bazel gates, editorial rules, escalation /
//! deferred-scope / no-op / CI-monitoring directives, and the design /
//! investigation / revision / conflict / CI-remediation fragments).

use std::path::Path;

use crate::ci_log_reader::{parse_buildkite_build_id, parse_buildkite_pipeline_slug};
use crate::conflict_diagnosis::ConflictDiagnosis;
use crate::structured_output::StructuredOutputKind;
use crate::work::{CiRemediation, ConflictResolution, Project, WorkExecution, WorkItem};
use crate::worker_setup::{WorkerKind, worker_kind_for_execution};
use boss_protocol::{EditorialRules, ExecutionKind, TaskKind, TemplatePolicy};

use super::work_item::{project_details, work_item_details, work_item_name, work_item_pr_url};

#[path = "prompt/block_boundary.rs"]
mod block_boundary;
#[path = "prompt/ci_monitoring.rs"]
mod ci_monitoring;
#[path = "prompt/design.rs"]
mod design;
#[path = "prompt/repo_gate.rs"]
mod repo_gate;
#[path = "prompt/revision_rebase.rs"]
mod revision_rebase;
#[path = "prompt/tool_use.rs"]
mod tool_use;
use block_boundary::block_boundary_fragment;
use ci_monitoring::ci_monitoring_directive;
use design::{compose_design_directive, compose_design_postmortem_directive};
pub(super) use revision_rebase::revision_conflict_notice;
use tool_use::{with_batched_search_directive, worker_wait_protocol_directive};

#[derive(bon::Builder)]
pub(super) struct ExecutionPromptParams<'a> {
    pub review_signal_checks: fn(&str) -> &'static [&'static str],
    execution: &'a WorkExecution,
    work_item: &'a WorkItem,
    workspace_path: &'a Path,
    parent_project: Option<&'a Project>,
    cube_change_id: Option<&'a str>,
    /// The coordinator's shared-store recovery result; never inferred from a lease.
    bookmark_recovery: Option<&'a (String, bool)>,
    restore_report: Option<&'a boss_engine_recovery::execution_bookmark::RestoreReport>,
    conflict_attempt: Option<&'a ConflictResolution>,
    ci_attempt: Option<&'a CiRemediation>,
    editorial_rules: Option<&'a EditorialRules>,
    /// `products.design_guidance` — markdown injected into the
    /// `[product-design-guidance]` block of the design-family directive
    /// only (`compose_design_directive` / `compose_design_postmortem_directive`).
    /// `None` / empty → no block, today's behaviour. Distinct from
    /// `editorial_rules` (GitHub-visible-surface rules, every kind) and
    /// `dispatch_preamble` (every kind, rendered outside this builder
    /// entirely — see `worker_spawn.rs`).
    design_guidance: Option<&'a str>,
    pr_template_set: &'a crate::pr_template::PrTemplateSet,
    #[builder(default)]
    editorial_enabled: bool,
    /// Whether `worker_signal_proposals_seam` is on — gates the worker-facing
    /// prompt half of this seam
    /// (`worker-proposal-api-replace-fragile-worker-to-engine-seams.md`):
    /// [`worker_escalation_protocol_directive`], the two Bazel pre-push gate
    /// blurbs, and [`no_op_completion_directive`]'s pointer. `false` (the
    /// flag's registry default) reproduces the exact marker-only
    /// text; `true` teaches the `"$BOSS_BIN" propose` verbs instead — see those
    /// functions' docs. This is the OTHER half of the flag: the engine's
    /// read path (`crate::completion::WorkerCompletionHandler::detect_and_file_worker_signals`)
    /// is gated by the same flag name read directly from
    /// `FeatureFlagsStore`; gating the prompt too is what makes "flag off"
    /// restore today's behavior exactly, prompt included — a worker must
    /// never be taught a verb the engine won't yet read proposals-first for.
    #[builder(default)]
    worker_signal_proposals_seam_enabled: bool,
    /// Whether `deferred_scope_proposals_seam` is on — gates the worker-facing
    /// prompt half of the deferred-scope seam migration: [`deferred_scope_directive`]. `false` (the
    /// flag's registry default) reproduces the exact marker-only text;
    /// `true` teaches `"$BOSS_BIN" propose deferred-scope` instead. This is the
    /// OTHER half of the flag: the engine's read path
    /// (`crate::completion::WorkerCompletionHandler::detect_and_record_deferred_scope`)
    /// is gated by the same flag name read directly from
    /// `FeatureFlagsStore`; gating the prompt too is what makes "flag off"
    /// restore today's behavior exactly, prompt included.
    #[builder(default)]
    deferred_scope_proposals_seam_enabled: bool,
    /// Whether `followup_proposals_seam` is on — gates the worker-facing
    /// prompt half of the follow-ups seam migration
    /// (`worker-proposal-api-replace-fragile-worker-to-engine-seams.md`): [`followups_emission_block`]. `false` (the flag's registry
    /// default) reproduces the exact structured-output-artifact-primary /
    /// `FOLLOWUPS:`-sentinel-fallback text; `true` teaches `"$BOSS_BIN" propose
    /// followup-task` instead. This is the OTHER half of the flag:
    /// `crate::completion::pr_transition`'s followups block, which counts a
    /// fallback hit whenever its legacy chain lands a follow-up not already
    /// covered by a `followup_task` proposal, is gated by the same flag
    /// name read directly from `FeatureFlagsStore`; gating the prompt too
    /// is what makes "flag off" restore today's behavior exactly, prompt
    /// included.
    #[builder(default)]
    followup_proposals_seam_enabled: bool,
    /// Whether `run_done_proposals_seam` is on — gates the worker-facing
    /// prompt half of the terminal-declaration migration:
    /// [`run_done_directive`], and the sentence
    /// [`pr_terminal_directive`] adds about declaring before the terminal
    /// push. `false` (the flag's registry default) omits the general
    /// "Declaring your run finished" section (the no-op prompts still teach
    /// `boss propose done --outcome no-changes-needed`); `true` teaches the
    /// verb for every outcome. This is the OTHER half of the flag: the engine's
    /// `evaluate_satisfied_deliverable_on_stop` gate is gated by the same flag
    /// name read directly from `FeatureFlagsStore`. Teaching the verb while
    /// the engine still infers would be harmless but pointless; gating the
    /// engine while the worker is never told the verb would hold every run
    /// to the backstop, so the two must move together. The no-op prompts
    /// ([`no_op_completion_directive`], [`revision_no_op_completion_directive`])
    /// are deliberately NOT behind this flag: `propose done --outcome
    /// no-changes-needed` is the only no-op channel, and the engine reads its
    /// durable stamp regardless of the flag.
    #[builder(default)]
    run_done_proposals_seam_enabled: bool,
    /// Whether `pr_created_proposals_seam` is on — gates the worker-facing
    /// prompt half of the PR-created-declaration seam: [`pr_terminal_directive`]
    /// teaches `propose pr-created` after a successful PR push, alongside the
    /// printed-URL line. `false` reproduces the pre-migration printed-URL-only
    /// text. The engine's `finalize_pr_transition` fallback-hit counter is
    /// gated by the same flag; gating the prompt too is what makes "flag off"
    /// restore today's behavior exactly, prompt included.
    #[builder(default)]
    pr_created_proposals_seam_enabled: bool,
    /// Already-merged `merge_order` siblings whose surfaces this forward-port
    /// must preserve (rendered lines). Empty for non-conflict revisions and
    /// for conflict revisions with no merged overlap partner.
    #[builder(default)]
    merge_order_preservation: &'a [String],
    /// Override for whether the execution workspace is a Bazel workspace.
    /// `None` means probe `workspace_path` on the local filesystem, but only
    /// when that path exists: a missing local path is not evidence the repo
    /// is non-Bazel (SSH composition sees a remote path). Remote spawns set
    /// this from an over-SSH marker probe before composing.
    bazel_workspace: Option<bool>,
    #[builder(default)]
    remote_workspace: bool,
    /// Whether this run gets the batched-search rule: independent searches and
    /// reads issued together in one turn. Applies to Standard workers only.
    #[builder(default)]
    batched_search: bool,
}

/// The structured-output payload this execution's prompt is built around —
/// the one `$BOSS_STRUCTURED_OUTPUT` names.
///
/// Each execution kind designates at most one: a reviewer produces a
/// `ReviewResult`, a triage agent a decision, a design-postmortem worker its
/// required uncompleted-work manifest, an implementer its optional followups.
/// The PR URL is deliberately *not* here — an implementer produces both, so it
/// gets its own path and env var (see [`structured_output_env_vars`]).
/// Returns `None` for kinds with no designated payload (answer agent, CI
/// remediation, plain design tasks).
pub fn designated_output_kind(execution: &WorkExecution, work_item: &WorkItem) -> Option<StructuredOutputKind> {
    match execution.kind {
        ExecutionKind::PrReview => Some(StructuredOutputKind::ReviewResult),
        ExecutionKind::AutomationTriage => Some(StructuredOutputKind::TriageDecision),
        // A `design_postmortem` task reuses `ProjectDesign` for dispatch, so
        // the payload is chosen by the task's own kind — matching the branch
        // in `compose_execution_prompt` that renders its directive.
        ExecutionKind::ProjectDesign => matches!(
            work_item,
            WorkItem::Task(t) | WorkItem::Chore(t) if t.kind == TaskKind::DesignPostmortem
        )
        .then_some(StructuredOutputKind::PostmortemFollowups),
        // Kept in lockstep with the `followups_emission_block` condition in
        // `compose_execution_prompt`: these are the kinds whose prompt carries
        // the followups instruction.
        ExecutionKind::TaskImplementation
        | ExecutionKind::ChoreImplementation
        | ExecutionKind::InvestigationImplementation
        | ExecutionKind::RevisionImplementation => Some(StructuredOutputKind::Followups),
        _ => None,
    }
}

/// Worker env carrying the structured-output artifact paths: the designated
/// payload's path as `$BOSS_STRUCTURED_OUTPUT` (when the kind has one) and the
/// PR-URL artifact's path as `$BOSS_PR_URL_OUTPUT`.
///
/// Built through [`crate::driver::default_structured_output_wiring`] so the
/// env-file contract has a single source of truth with the driver's
/// [`crate::driver::AgentDriver::structured_output_wiring`] default. The
/// operative instruction is always the literal path embedded in the prompt —
/// the worker writes the file directly, not by expanding env vars — but
/// exporting them keeps the convention self-documenting in the pane and lets
/// a script resolve it.
pub(super) fn structured_output_env_vars(
    dir: &Path,
    execution: &WorkExecution,
    work_item: &WorkItem,
) -> Vec<(String, String)> {
    use crate::driver::{StructuredOutputRequest, default_structured_output_wiring};

    let mut env = Vec::new();
    let pr_path = crate::structured_output::path_for(dir, &execution.id, StructuredOutputKind::PrUrl);
    env.extend(
        default_structured_output_wiring(&StructuredOutputRequest {
            kind: StructuredOutputKind::PrUrl,
            result_path: &pr_path,
            schema: None,
        })
        .env,
    );
    if let Some(kind) = designated_output_kind(execution, work_item) {
        let path = crate::structured_output::path_for(dir, &execution.id, kind);
        env.extend(
            default_structured_output_wiring(&StructuredOutputRequest {
                kind,
                result_path: &path,
                schema: None,
            })
            .env,
        );
    }
    env
}

pub(super) fn compose_execution_prompt(params: ExecutionPromptParams<'_>) -> String {
    let batched_search =
        params.batched_search && worker_kind_for_execution(&params.execution.kind) == WorkerKind::Standard;
    let prompt = with_bazel_caching_rule(compose_execution_prompt_body(params));
    if batched_search {
        with_batched_search_directive(prompt)
    } else {
        prompt
    }
}

fn compose_execution_prompt_body(params: ExecutionPromptParams<'_>) -> String {
    let ExecutionPromptParams {
        review_signal_checks,
        execution,
        work_item,
        parent_project,
        workspace_path,
        cube_change_id,
        bookmark_recovery,
        restore_report,
        conflict_attempt,
        ci_attempt,
        editorial_rules,
        design_guidance,
        pr_template_set,
        editorial_enabled,
        worker_signal_proposals_seam_enabled,
        deferred_scope_proposals_seam_enabled,
        followup_proposals_seam_enabled,
        run_done_proposals_seam_enabled,
        pr_created_proposals_seam_enabled,
        merge_order_preservation,
        bazel_workspace,
        remote_workspace,
        batched_search: _,
    } = params;
    let bazel_workspace = if remote_workspace {
        bazel_workspace
    } else {
        resolved_bazel_workspace(workspace_path, bazel_workspace)
    };
    // Phase 9 #29: ci_remediation has its own templated prompt — embed
    // the engine-collected log excerpt, the failing-check set, and the
    // attempt-kind-specific playbook (rebase-first for `fix`, just the
    // retrigger CLI for `retrigger`).
    if execution.kind == ExecutionKind::CiRemediation
        && let Some(attempt) = ci_attempt
    {
        return compose_ci_remediation_prompt(
            execution,
            work_item,
            workspace_path,
            cube_change_id,
            attempt,
            /* test_command */ None,
            bazel_workspace,
        );
    }
    let cube = boss_engine_worker_bin::WORKER_CUBE_INVOCATION;
    let mut prompt = String::new();
    prompt.push_str("You are a reusable worker running one execution inside a dedicated repo workspace.\n");
    prompt.push_str("The current session cwd is already set to that workspace.\n");
    prompt.push_str("Do the work directly in the repository checkout before ending this run.\n");
    prompt.push_str(project_terms_directive());
    if matches!(
        execution.kind,
        ExecutionKind::TaskImplementation
            | ExecutionKind::ChoreImplementation
            | ExecutionKind::InvestigationImplementation
            | ExecutionKind::RevisionImplementation
            | ExecutionKind::ConflictResolution
    ) {
        prompt.push_str(block_boundary_fragment());
    } else {
        prompt.push_str(
            "Avoid asking the human for permission during this pass; when you need review or \
             direction, stop and summarize it clearly.\n\n",
        );
    }

    let existing_pr_url = work_item_pr_url(work_item);
    prompt.push_str(&crate::execution_bookmark_recovery::recovery_instructions(
        bookmark_recovery,
        restore_report,
    ));
    if let Some(pr_url) = existing_pr_url {
        let pr_number = boss_github::pr_url::pr_number_from_url(pr_url)
            .map(|n| n.to_string())
            .unwrap_or_else(|| "?".into());
        prompt.push_str(&format!(
            "## RESUME EXISTING PR\n\nThis task has an existing open PR (#{pr_number}) at {pr_url}. The engine has already positioned this workspace. Do NOT run `jj new main` or repeat `workspace goto`: inspect `jj status`, `jj diff`, and the inherited history, then add commits to the existing branch. Push with `{cube} pr update --branch <branch-name>`. Do not open a parallel PR. If the branch is unavailable, surface the reason; A merge conflict on that branch is not a resume failure: rebase, resolve, verify, and continue.\n\n"
        ));
    }

    let expected_branch = boss_engine_storage_values::branch_identity::expected_branch_name(
        &execution.id,
        &execution.branch_naming,
        execution.worker_branch_prefix.as_deref(),
    );
    prompt.push_str("Execution context:\n");
    prompt.push_str(&format!("- execution id: `{}`\n", execution.id));
    prompt.push_str(&format!("- execution kind: `{}`\n", execution.kind));
    prompt.push_str(&format!("- workspace: `{}`\n", workspace_path.display()));
    prompt.push_str(&format!("- task: `{}`\n", work_item_name(work_item)));
    // Publication uses the execution branch only for a new PR. Revisions
    // publish to the existing parent PR branch.
    if existing_pr_url.is_none() && execution.kind != ExecutionKind::RevisionImplementation {
        prompt.push_str(&format!(
            "- expected branch name: `{expected_branch}` — the engine uses this branch name to find your PR. Create it with `jj bookmark set {expected_branch} -r @` immediately before `\"$CUBE_BIN\" pr create` and push to this exact bookmark name.\n",
        ));
    }
    if let Some(cube_change_id) = cube_change_id {
        prompt.push_str(&format!("- local change: `{}`\n", cube_change_id));
    }
    // For any project-scoped task — the synthetic `kind = 'design'`
    // task plus ordinary `project_task` rows — the interesting
    // context (what the project is for, its goal) lives on the
    // parent project rather than on the task row. Surface it inline
    // so the worker has the project's name/goal/description to
    // anchor against, regardless of the execution kind.
    if let Some(project) = parent_project {
        prompt.push_str(&format!("- parent project: `{}`\n", project.name));
        if let Some(details) = project_details(project) {
            prompt.push_str("- project details:\n");
            prompt.push_str(details.trim_end());
            prompt.push('\n');
        }
    }
    prompt.push('\n');
    // Inject [editorial-rules] block when editorial controls are enabled (gated by
    // the `editorial_controls` feature flag — default OFF). When disabled the block
    // is omitted entirely so the worker gets no editorial instructions and the
    // PreToolUse hook is a no-op (nothing downstream enforces).
    if editorial_enabled {
        prompt.push_str(&render_editorial_rules_block(editorial_rules, pr_template_set));
        prompt.push('\n');
    }
    match execution.kind {
        ExecutionKind::ProjectDesign => {
            // A `design_postmortem` task reuses `ProjectDesign` for dispatch/
            // lifecycle purposes (same doc-PR handling, same repo resolution
            // — see `exec_status_helpers`), but its remit is the opposite of
            // an initial design task: update the *existing* doc to reflect
            // what shipped, not author a new one. Branch on the task's own
            // `kind` (not `execution.kind`) to give it the right directive.
            let is_postmortem = matches!(
                work_item,
                WorkItem::Task(t) | WorkItem::Chore(t) if t.kind == TaskKind::DesignPostmortem
            );
            if is_postmortem {
                prompt.push_str(&compose_design_postmortem_directive(
                    parent_project,
                    &crate::structured_output::default_path_string(
                        &execution.id,
                        StructuredOutputKind::PostmortemFollowups,
                    ),
                    design_guidance,
                ));
            } else {
                prompt.push_str(&compose_design_directive(parent_project, design_guidance));
            }
        }
        ExecutionKind::InvestigationImplementation => {
            prompt.push_str(&compose_investigation_directive());
            prompt.push_str(check_bypass_prohibition_text());
        }
        ExecutionKind::RevisionImplementation => {
            prompt.push_str(&compose_revision_directive(
                execution,
                work_item,
                workspace_path,
                conflict_attempt,
                ci_attempt,
                merge_order_preservation,
                (
                    bookmark_recovery.is_some_and(|(_, has_work)| *has_work),
                    worker_signal_proposals_seam_enabled,
                    deferred_scope_proposals_seam_enabled,
                    run_done_proposals_seam_enabled,
                    bazel_workspace,
                    remote_workspace,
                ),
            ));
        }
        ExecutionKind::TaskImplementation | ExecutionKind::ChoreImplementation => {
            prompt.push_str(
                "Expected outcome for this run:\n- implement the requested change in the workspace,\n- run relevant local validation when practical,\n- stop once the work is ready for a human to review or redirect.\n",
            );
            prompt.push_str(check_bypass_prohibition_text());
        }
        ExecutionKind::AnswerAgent => {
            // Read-only answer agent: it never touches the workspace or opens a
            // PR — its whole mandate is to answer the question and post one
            // thread reply. (The full answer-agent prompt is composed by the answer-agent composer;
            // this arm keeps the generic composer sane and PR-free if reached.)
            prompt.push_str(
                "Expected outcome for this run:\n- read what you need to answer the question accurately,\n- post exactly one comprehensive reply to the comment thread,\n- take no other action — you are read-only.\n",
            );
        }
        ExecutionKind::Progression => {
            // Administrative agent bound to a stuck item: it holds no checkout
            // and delivers no PR. (The diagnosis packet is composed by the
            // progression brief composer; this arm keeps the generic composer
            // sane and PR-free if reached.)
            prompt.push_str(
                "Expected outcome for this run:\n- diagnose why this work item is stuck from what the engine has recorded,\n- take no repository action: you hold no checkout and open no PR,\n- end the run with a `\"$BOSS_BIN\" propose done` declaration.\n",
            );
        }
        ExecutionKind::PrReviewGuide => {
            // Enforced read-only review-guide generator: a pinned read-only
            // workspace, no PR. (The full review-guide prompt with the
            // comparison manifest and git-read instructions is composed by
            // `compose_review_guide_prompt`; this arm keeps the generic
            // composer sane and proposal-only if ever reached.)
            prompt.push_str(
                "Expected outcome for this run:\n- read the source you need from your pinned read-only workspace using Read/Grep/Glob or read-only git commands,\n- submit the finished Markdown via `\"$BOSS_BIN\" propose review-guide --body '<literal>'`,\n- submission is the only permitted write operation; read-only source exploration is permitted.\n",
            );
        }
        ExecutionKind::AutomationTriage
        | ExecutionKind::CiRemediation
        | ExecutionKind::ConflictResolution
        | ExecutionKind::PrReview
        | ExecutionKind::ProductDesign => {
            prompt.push_str(
                "Expected outcome for this run:\n- make concrete progress on the assigned work,\n- leave the workspace in a reviewable state,\n- stop with a concise review summary.\n",
            );
            if execution.kind == ExecutionKind::ConflictResolution {
                prompt.push_str(check_bypass_prohibition_text());
            }
        }
    }
    if matches!(
        execution.kind,
        ExecutionKind::TaskImplementation
            | ExecutionKind::ChoreImplementation
            | ExecutionKind::ProjectDesign
            | ExecutionKind::InvestigationImplementation
    ) {
        prompt.push_str(&crate::prompt_fragments::prepush_rebase_fragment());
    }
    // Issue #804: code-touching implementation chores were pushing to PR
    // branches without a local build, and CI repeatedly caught errors a
    // local `bazel build`/`bazel test` of the touched targets would have
    // surfaced. Inject a hard pre-push build gate matching the detected
    // build system: Bazel workspaces keep the Bazel wording; every other
    // confirmed non-Bazel repo gets a gate built from its own documented
    // commands. An unresolved build system (missing local path, no
    // override) gets a discovery gate rather than being treated as
    // non-Bazel. Docs-only kinds (design/investigation) are excluded;
    // revisions get the gate inside `compose_revision_directive`.
    if matches!(
        execution.kind,
        ExecutionKind::TaskImplementation | ExecutionKind::ChoreImplementation
    ) {
        prompt.push_str(&prepush_gate_text(
            bazel_workspace,
            (!remote_workspace).then_some(workspace_path),
            false,
            worker_signal_proposals_seam_enabled,
            run_done_proposals_seam_enabled,
        ));
    }
    if matches!(
        execution.kind,
        ExecutionKind::TaskImplementation
            | ExecutionKind::ChoreImplementation
            | ExecutionKind::ProjectDesign
            | ExecutionKind::InvestigationImplementation
    ) {
        // Acceptance criterion: the engine watches for a PR URL on the
        // run's branch when claude stops. If the worker stops without
        // pushing/opening one, the run is treated as incomplete and
        // the worker is automatically probed to produce a PR. Stating
        // this up front avoids the probe round-trip when the worker
        // would otherwise have stopped at "I made the changes" with
        // nothing pushed.
        //
        // AI #6 (incident 001): the branch name is engine-supplied —
        // `expected branch name` above. Workers MUST push to that
        // bookmark name, because the cold-path detector now reads
        // `gh pr list --head <expected-branch>` (a unique-by-construction
        // signal) instead of the structurally-unsafe shared-store jj
        // bookmark scan that produced the May 14 PR fan-out.
        //
        // When the chore already has a pr_url, the acceptance criterion
        // changes: the worker pushes to the existing PR branch instead of
        // creating a new one. The engine's staged-URL detector captures
        // the URL from `gh pr view` output at the end of the run.
        // PRIMARY channel for the PR URL: an engine-owned artifact file the
        // worker writes (design: agent-driver abstraction §1.6 — file-based
        // StructuredOutput). Driver-agnostic: no transcript convention, no
        // hook stream, just a path. The final-message line below stays as the
        // Claude driver's fallback producer, and the `PostToolUse` capture of
        // `gh pr create` stdout remains as its hook-derived one.
        let pr_url_artifact = crate::structured_output::default_path_string(&execution.id, StructuredOutputKind::PrUrl);
        prompt.push_str("\nPublication context:\n");
        if let Some(pr_url) = existing_pr_url {
            let pr_number = boss_github::pr_url::pr_number_from_url(pr_url)
                .map(|n| n.to_string())
                .unwrap_or_else(|| "?".into());
            let repo_slug = git_utils::repo_slug::parse_github_slug(&execution.repo_remote_url)
                .unwrap_or_else(|| "<owner/repo>".into());
            prompt.push_str(&format!(
                "- Bound PR: {pr_url}; inspection command: `gh pr view {pr_number} -R {repo_slug}`.\n",
            ));
        } else {
            prompt.push_str(&format!(
                "- Immediately before `\"$CUBE_BIN\" pr create`, create the publication bookmark: `jj bookmark set {expected_branch} -r @`.\n"
            ));
        }
        prompt.push_str(&format!(
            "- Record the PR URL in `{pr_url_artifact}` as `{{\"pr_url\": \"<the url>\"}}` (also exported as `$BOSS_PR_URL_OUTPUT`). This external artifact is the engine's primary URL channel; the final-response URL in the generated rules is its fallback.\n",
        ));
        if pr_created_proposals_seam_enabled {
            let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
            prompt.push_str(&format!(
                "- After opening or updating the PR, submit `{boss} propose pr-created --url <the PR URL>` (add `--branch <branch-name>` when useful for verification). Submission is synchronous and validated immediately.\n",
            ));
        }
        // Warn that PR creation is terminal — the engine reaps the worker
        // immediately after the PR is opened. Workers must finish everything
        // BEFORE opening the PR; no followup turn is possible.
        prompt.push_str(&pr_terminal_directive(
            run_done_proposals_seam_enabled,
            pr_created_proposals_seam_enabled,
        ));
        // Issue #899: hand the worker the engine's CI-completion definition
        // so it stops once CI is effectively green rather than polling
        // forever on human-gated checks (e.g. LinkedIn's `Owner Approval`).
        prompt.push_str(&ci_monitoring_directive(execution, review_signal_checks));
        // Incident 2026-07-02 (exec_18b5243e65ff188_2d): teach the
        // full escalation/blocker marker syntax so a well-formed marker is
        // the default, not a lucky accident — see the function doc for why.
        prompt.push_str(&worker_escalation_protocol_directive(
            worker_signal_proposals_seam_enabled,
        ));
        prompt.push_str(&worker_wait_protocol_directive());
        // Teach chore/task workers the `[deferred-scope]` marker so a
        // deliberate scope narrowing is recorded, not just claimed in prose
        // ("filed as a followup") that nothing actually tracks (root cause:
        // PR #765).
        if matches!(
            execution.kind,
            ExecutionKind::TaskImplementation | ExecutionKind::ChoreImplementation
        ) {
            prompt.push_str(&deferred_scope_directive(deferred_scope_proposals_seam_enabled));
        }
        // Give a fresh-PR chore/task implementation worker a SANCTIONED
        // way to terminate as "the work was already done". Without it, a worker
        // that correctly finds an empty diff stops and explains — and the
        // engine's Stop-boundary handler then nudges it to "produce a PR"
        // forever. Only for the no-existing-PR flow: when a PR already exists,
        // an empty diff means "already pushed", handled by the push-to-existing
        // path, not by closing the task as a no-op.
        if existing_pr_url.is_none()
            && matches!(
                execution.kind,
                ExecutionKind::TaskImplementation | ExecutionKind::ChoreImplementation
            )
        {
            prompt.push_str(&no_op_completion_directive(worker_signal_proposals_seam_enabled));
        }
    }
    // Attentions creation pipeline (design: attentions.md): implementation
    // workers may surface out-of-scope follow-on work as a `FOLLOWUPS:` block
    // the engine parses at completion. Design workers use the questions
    // manifest instead, so they are excluded here.
    if matches!(
        execution.kind,
        ExecutionKind::TaskImplementation
            | ExecutionKind::ChoreImplementation
            | ExecutionKind::InvestigationImplementation
            | ExecutionKind::RevisionImplementation
    ) {
        prompt.push_str(&followups_emission_block(
            &crate::structured_output::default_path_string(&execution.id, StructuredOutputKind::Followups),
            followup_proposals_seam_enabled,
        ));
    }
    // Terminal run-done declaration — emitted for EVERY execution kind,
    // unlike every other seam directive above. The kinds that never open a
    // PR (reviews, triage, conflict resolutions, revisions) are exactly the
    // ones whose ending the engine could otherwise only infer, so scoping
    // this to PR-producing kinds would miss the cases it exists for.
    prompt.push_str(&run_done_directive(
        run_done_proposals_seam_enabled,
        worker_signal_proposals_seam_enabled,
        conflict_attempt.is_some(),
        worker_kind_for_execution(&execution.kind) == WorkerKind::Standard,
        bazel_workspace,
    ));
    prompt.push_str("\nRespond with concise markdown using exactly these sections:\n");
    prompt.push_str("## Summary\n## Validation\n## Open Questions\n");
    if let Some(details) = work_item_details(work_item) {
        prompt.push_str("\nThe task you were assigned follows.\n\n## Task description\n\n- details:\n");
        prompt.push_str(details.trim_end());
        prompt.push('\n');
    }
    prompt
}

/// True when `workspace_path` is the root of a Bazel workspace — i.e. a
/// `MODULE.bazel`, `WORKSPACE`, or `WORKSPACE.bazel` marker file sits at
/// the root. Callers that need a product decision must go through
/// [`resolved_bazel_workspace`]: a missing path is not a confirmed
/// non-Bazel repo.
fn is_bazel_workspace(workspace_path: &Path) -> bool {
    ["MODULE.bazel", "WORKSPACE", "WORKSPACE.bazel"]
        .iter()
        .any(|marker| workspace_path.join(marker).exists())
}

/// Resolve whether the workspace is Bazel.
///
/// An explicit override always wins (remote SSH composition sets this
/// from a probe on the execution host). When there is no override, a
/// local marker probe is used only if `workspace_path` exists. A missing
/// path returns `None` rather than `Some(false)`: that is how a remote
/// workspace looks from the engine host, and it must not produce the
/// non-Bazel "do NOT run bazel" gate.
fn resolved_bazel_workspace(workspace_path: &Path, bazel_workspace: Option<bool>) -> Option<bool> {
    if let Some(value) = bazel_workspace {
        return Some(value);
    }
    if !workspace_path.exists() {
        return None;
    }
    Some(is_bazel_workspace(workspace_path))
}

/// Pre-push gate matching the detected build system. `None` (unresolved)
/// emits a discovery gate: identify markers on the execution host, then
/// apply the matching policy; if nothing is discoverable, stop as blocked.
fn prepush_gate_text(
    bazel_workspace: Option<bool>,
    workspace_path: Option<&Path>,
    conflict_resolution: bool,
    worker_signal_seam_enabled: bool,
    run_done_seam_enabled: bool,
) -> String {
    match bazel_workspace {
        Some(true) if conflict_resolution => bazel_conflict_resolution_gate_text(worker_signal_seam_enabled),
        Some(true) => bazel_prepush_gate_text(worker_signal_seam_enabled, run_done_seam_enabled),
        Some(false) => repo_gate::non_bazel_gate_text(workspace_path, conflict_resolution, worker_signal_seam_enabled),
        None => repo_gate::unresolved_gate_text(conflict_resolution, worker_signal_seam_enabled, run_done_seam_enabled),
    }
}

/// Shared instruction: never kill Bazel / checkleft with a short shell
/// `timeout`. A still-compiling build is progress; polling is the wait
/// bound. If a hard cap is unavoidable it must be at least two hours, and
/// a timeout must never restart the same command under the same cap.
fn bazel_no_shell_timeout_clause(run_done_seam_enabled: bool) -> &'static str {
    if run_done_seam_enabled {
        "Do not wrap `bazel build`, `bazel test`, `bazel run`, or `checkleft run` in a shell `timeout`. Bazel's own per-test timeouts (test size and timeout attributes) are what bound tests. A build that is still compiling with no errors is making progress, even when it is slow because other builds share the machine. If a wait bound is needed (for example a polling yield), keep polling the running command instead of killing it. If a hard cap is ever unavoidable, it must be at least two hours, and a timeout must never be treated as a reason to rerun the same command under the same cap. On a timeout of some other command, follow the failure paragraph below (retry the specific target; a timeout is not by itself a reason to stop), do not idle."
    } else {
        "Do not wrap `bazel build`, `bazel test`, `bazel run`, or `checkleft run` in a shell `timeout`. Bazel's own per-test timeouts (test size and timeout attributes) are what bound tests. A build that is still compiling with no errors is making progress, even when it is slow because other builds share the machine. If a wait bound is needed (for example a polling yield), keep polling the running command instead of killing it. If a hard cap is ever unavoidable, it must be at least two hours, and a timeout must never be treated as a reason to rerun the same command under the same cap. On a timeout of some other command, treat it as a blocker (below), do not retry-and-idle."
    }
}

/// Pre-push build gate for Bazel workspaces (issue #804). Workers were
/// pushing code-touching chores to PR branches without a local build,
/// and CI repeatedly caught errors a local `bazel build`/`bazel test` of
/// the touched targets would have surfaced (stale crate_universe
/// lockfiles, gazelle validation, clippy `await_holding_lock`). The
/// loose "please verify" prose in chore descriptions did not hold, so
/// this states the requirement as a hard gate in the worker prompt.
///
/// Selected at compose time from the resolved build system; remote
/// composition passes the result of a probe on the execution host as an
/// override into [`ExecutionPromptParams`].
///
/// `worker_signal_seam_enabled` mirrors `worker_signal_proposals_seam` (see
/// [`worker_escalation_protocol_directive`]): `true` points a build-gate
/// failure at `"$BOSS_BIN" propose blocked`; `false` reproduces the pre-migration
/// `[blocked]` marker sentence, so a worker on the flag-off path is never
/// told to call a verb the engine won't yet honor proposals-first.
///
/// `run_done_seam_enabled` mirrors `run_done_proposals_seam`. When off, a
/// real failure or timeout is an absolute stop: do not push red code.
/// When on, that absolute stop is replaced by the same evidence-gated
/// unattributable-failure exception [`run_done_directive`] teaches for the
/// terminal outcome, so a worker who reaches this gate is told they MAY
/// push a still-red target that is evidenced as pre-existing or
/// environmental — not merely which outcome to declare after the fact.
/// The two flags are independently toggleable; this function must not
/// teach `propose blocked` unless `worker_signal_seam_enabled` is on.
pub(crate) fn bazel_prepush_gate_text(worker_signal_seam_enabled: bool, run_done_seam_enabled: bool) -> String {
    let blocked_action = if worker_signal_seam_enabled {
        "Call `\"$BOSS_BIN\" propose blocked --reason \"...\"` naming the failing/timed-out command and its output, and stop (see \"If you are blocked or the work is bigger than estimated\" below for the exact syntax)"
    } else {
        "Emit a `[blocked] reason=\"...\"` marker in your final response naming the failing/timed-out command and its output, and stop (see \"If you are blocked or the work is bigger than estimated\" below for the exact syntax)"
    };
    let clean_bullet = if run_done_seam_enabled {
        "- Both `bazel build` and `bazel test` must finish clean — exit 0, no build errors, no failing tests — before you push, unless a still-red target is evidence-backed as pre-existing or environmental (see the validation-failure exception in \"Declaring your run finished\"). Clippy/lint is not reported by bazel; it runs at push time via the checkleft guard (and in CI).\n"
    } else {
        "- Both `bazel build` and `bazel test` must finish clean — exit 0, no build errors, no failing tests — before you push. Clippy/lint is not reported by bazel; it runs at push time via the checkleft guard (and in CI).\n"
    };
    let timeout_clause = bazel_no_shell_timeout_clause(run_done_seam_enabled);
    let background_wait = crate::prompt_fragments::background_wait_declaration("\"$BOSS_BIN\"");
    let failure_sentence = if run_done_seam_enabled {
        format!(
            "If the build or tests actually fail or actually time out — a real command that ran and returned a failing or timed-out result — do NOT idle waiting on them. Deciding on your own that the run has gone on long enough is not a failure or a timeout. A command still producing output is slow, not wedged — wait for it. A command producing no output and no progress is wedged: inspect that invocation's logs rather than guessing, and do not wrap `bazel build`, `bazel test`, `bazel run`, or `checkleft run` in a shell `timeout` to force a result — keep polling a still-running command. For failure attribution, bounded retries, base reproduction, and the evidence-backed exception allowing a still-red target to be pushed, follow the validation-failure rule in \"Declaring your run finished\" below. That rule governs both this push and the terminal outcome. If the failure is attributable to your change and you cannot fix it, do NOT push red code. {blocked_action}. Escalating a blocker is correct; pushing a known-broken branch you caused — or hanging on a wedged build — is not.\n"
        )
    } else {
        format!(
            "If the build or tests actually fail or actually time out — a real command that ran and returned a failing or timed-out result — do NOT push red code and do NOT idle waiting on them. Deciding on your own that the run has gone on long enough is not a failure or a timeout, and is never a reason to stop short of a clean result. A command still producing output is slow, not wedged — wait for it. A command producing no output and no progress is wedged: inspect that invocation's logs rather than guessing, and do not wrap `bazel build`, `bazel test`, `bazel run`, or `checkleft run` in a shell `timeout` to force a result — keep polling a still-running command. {blocked_action}. Escalating a blocker is correct; pushing a known-broken branch — or hanging on a wedged build — is not.\n"
        )
    };
    format!(
        "\n## Pre-push build gate (Bazel workspace)\n\
         \n\
         This repository is a Bazel workspace (a `MODULE.bazel`/`WORKSPACE` marker was found at the workspace root). Before you push a branch or update a PR with code changes, you MUST run a clean local build and test of what you touched and confirm both pass. \"I think it should work\" or \"the change looks correct\" is NOT a substitute for running the build — repeated rounds of CI breakage have come from workers skipping this step.\n\
         \n\
         Required before pushing:\n\
         - `bazel build` every target you changed and `bazel test` their tests, excluding credential-only live probes tagged `requires-credentials` (`except attr(tags, \"requires-credentials\", //...)`). Use `bazel query` to resolve the target labels covering the files you edited if you are unsure which they are.\n\
         - If reverse dependencies are quick to enumerate, build them too so you don't break consumers: `bazel query 'rdeps(//..., <changed-target>)'`, then build the results.\n\
         - If a CI workflow file exists (`.github/workflows/*.yml`), open it and mirror the exact bazel target set it builds/tests (these repos typically run `bazel build //...` or a curated rollup). Run that same command locally so your gate matches what CI will enforce.\n\
         {clean_bullet}\
         \n\
         Prefer to run every long-running build-class command (Bazel, checkleft, tests, etc.) in the FOREGROUND and read its exit code directly. For a tool that yields a session, FOREGROUND means keep polling that session until it returns `exit_code`; it does not mean issue one invocation and discard its session handle. Backgrounding one (a trailing shell `&` or a backgrounded/asynchronous invocation) is the exception, not the default. {background_wait} {timeout_clause} To diagnose a command, inspect only this invocation's output base and logs; never infer ownership or blockage from global process-name matches.\n\
         \n\
         {failure_sentence}"
    )
}

/// Pre-push gate for a **conflict-resolution** revision on a Bazel
/// workspace. Confirmed non-Bazel repos receive
/// [`repo_gate::non_bazel_gate_text`] from [`prepush_gate_text`] instead
/// (compile, type-check, and the repo's documented test commands).
///
/// This deliberately differs from the ordinary Bazel pre-push gate: a
/// conflict-resolution revision's job is to make the PR mergeable again
/// (the *merge-correctness* gate), not to certify the whole PR's test
/// suite. The full `bazel test //...` belongs to the PR's own CI, which
/// runs on the branch the worker pushes. Blocking the push behind a long
/// or flaky full-suite run is exactly how a correct resolution gets
/// stranded unpushed and lost on reap (the loop this fix addresses).
///
/// The verify gate is NOT skipped: the merged code must COMPILE
/// (`bazel build` of the touched/upstream targets) and any rebase-
/// invalidated generated artifact (e.g. `MODULE.bazel.lock`) must be
/// regenerated before pushing. The tests of targets affected by the
/// conflicted files also run pre-push; the full suite runs post-push in CI.
///
/// The conflict-resolution pre-push gate prompt block, independent of any
/// filesystem probe. Remote composition selects it via the Bazel override
/// on [`ExecutionPromptParams`]. See [`bazel_prepush_gate_text`] for what
/// `seam_enabled` selects.
pub(crate) fn bazel_conflict_resolution_gate_text(seam_enabled: bool) -> String {
    let background_wait =
        crate::prompt_fragments::background_wait_declaration(boss_engine_worker_bin::WORKER_BOSS_INVOCATION);
    let failure_sentence = if seam_enabled {
        "If `bazel build` or the affected-test run fails or times out, do NOT push. A successful build and a passing affected-test run are required before delivery. Deciding on your own that the run has gone on long enough is not a build failure, and is never a reason to stop short of a clean build. Fix the resolution, or — if it needs a human decision — follow the stop conditions below. Do NOT idle waiting on a wedged build; call `\"$BOSS_BIN\" propose blocked --reason \"...\"` naming the failure and stop.\n"
    } else {
        "If `bazel build` or the affected-test run fails or times out, do NOT push. A successful build and a passing affected-test run are required before delivery. Deciding on your own that the run has gone on long enough is not a build failure, and is never a reason to stop short of a clean build. Fix the resolution, or — if it needs a human decision — follow the stop conditions below. Do NOT idle waiting on a wedged build; emit a `[blocked] reason=\"...\"` marker naming the failure and stop.\n"
    };
    format!(
        "\n## Pre-push gate for conflict resolution (Bazel workspace) — merge correctness first, then push\n\
         \n\
         This repository is a Bazel workspace. For a conflict-resolution revision the gate you MUST clear before pushing is **merge correctness**: a clean build plus the tests of the targets affected by the conflicted files, not the full test suite.\n\
         \n\
         Required BEFORE you push (step 4):\n\
         - Regenerate any generated/lock artifact the rebase invalidated and include it in your commit. The common one is `MODULE.bazel.lock`: run `bazel mod deps --lockfile_mode=update` (or build any target, which refreshes it) and stage the result.\n\
         - `bazel build` the targets your resolution touched AND the targets the rebased-in upstream change touches. Use `bazel query` to resolve labels if unsure. The merged code MUST COMPILE — a conflict resolution that does not build is wrong and must not be pushed.\n\
         - Run the build in the FOREGROUND and read its exit code directly. Do not wrap `bazel build` in a shell `timeout`. {background_wait}\n\
         \n\
         - After the build is clean, run the tests for the targets affected by the files that had conflicts — NOT the whole suite. Resolve them with `bazel query 'kind(\".*_test rule\", rdeps(//..., set(<conflicted source files>))) except attr(tags, \"requires-credentials\", //...)'` (or the repo's equivalent), then run `bazel test` on that set and report the exact command and its exit code. Excluding only `requires-credentials`-tagged targets (credential-only live probes that cannot run in a credential-stripped worker sandbox) keeps credential-free affected tests, including manual loopback and fixture targets, in scope. Every source file that conflicted always selects its dependent tests, including tests of the upstream change you merged with (a merge that compiles can still violate an ordering or registry invariant that a fast unit test checks).\n\
         - Lockfiles regenerated deterministically as part of the resolution (e.g. `MODULE.bazel.lock`, `Cargo.lock`) do NOT on their own select tests: their reverse dependencies are effectively everything. Leave them out of the query set. If no source file conflicted, there is no affected-test set to run.\n\
         - If the affected-test query itself fails, report the failing command and its output and stop as blocked (see the failure handling below). Do NOT skip the tests.\n\
         - Do NOT run the full `bazel test //...` suite in this gate, and do not disable or bypass Bazel caching.\n\
         \n\
         Then PUSH (step 4) once the build is clean and the affected tests pass. Do NOT block the push on a full `bazel test //...`.\n\
         \n\
         Why only the affected tests: making the PR mergeable again is the conflict-resolution step's deliverable, and the PR's own CI runs the full `bazel test` suite on the branch you push. But the tests that cover the conflicted files are cheap and are exactly where a wrong merge shows up, so they must pass before the push. Stalling the push behind a long or flaky full-suite run is how a correct resolution gets stranded.\n\
         \n\
         {failure_sentence}"
    )
}

/// Insert `rule` directly under the prompt's opening line, where the rules
/// every worker inherits sit.
pub(super) fn insert_under_opening_line(prompt: String, rule: &str) -> String {
    match prompt.split_once('\n') {
        Some((opening, rest)) => format!("{opening}\n{rule}{rest}"),
        None => format!("{prompt}{rule}"),
    }
}

/// Apply the cache policy to generic and separately composed worker prompts.
pub(super) fn with_bazel_caching_rule(prompt: String) -> String {
    insert_under_opening_line(prompt, bazel_caching_rule_text())
}

/// Append cache policy without splitting a pinned template.
pub(super) fn append_bazel_caching_rule(prompt: String) -> String {
    format!("{prompt}{}", bazel_caching_rule_text())
}

fn bazel_caching_rule_text() -> &'static str {
    "\n**Trust Bazel's caching.** Bazel's action cache, disk cache and remote cache are reliable. Never disable, bypass or bust them in CI steps, scripts, verification gates, or as a debugging reflex. That means no `--disk_cache=` overrides, no `--remote_accept_cached=false`, no `--noremote_*` or `--nouse_action_cache`, no `bazel clean` \"to be sure\", no cache-key-busting env/`--action_env` changes, and no \"rebuild uncached and compare\" determinism checks. If a result looks stale, treat it as a defect to root-cause (an undeclared input, a non-hermetic action, a toolchain auto-detection leak) and fix that. Never route around the cache. The one documented exception is `bazel clean --expunge` to repair Xcode/Apple-toolchain config after an Xcode or macOS upgrade.\n"
}

/// The one writing rule every dispatch kind inherits: how to word PR titles
/// and bodies, commit messages, and source comments and docs.
///
/// Workers copy whatever nouns the surrounding prompt uses into text that
/// reviewers read on GitHub, where the engine's own vocabulary means nothing.
/// The rest of the prompt avoids those nouns (pinned by
/// `worker_prompts_for_every_dispatch_kind_avoid_internal_vocabulary`); this
/// rule states the expectation outright without enumerating them, so it does
/// not teach the very terms it is about.
pub(super) fn project_terms_directive() -> &'static str {
    "\n**Write in project terms.** PR titles and bodies, commit messages, and any comments or docs you add to source must describe the change and why it is needed purely in terms of the project: what behaviour changes and the motivation. Do not refer to the text you were given, who assigned it, or the system that dispatched the work. To point at related work, cite the public PR or issue. Phrase approvals neutrally, for example \"approved by the repo owner\".\n\n"
}

/// Hard constraint text forbidding check/CI bypasses. Injected into every
/// prompt surface where a worker might encounter a failing check or CI failure.
fn check_bypass_prohibition_text() -> &'static str {
    r#"
**Hard constraint — fix failing checks at the root cause; never bypass them.**
Do not suppress failures with exclusions/allowlists (`CHECKS.yaml`, checkleft), lint-disable comments, `allow_bypass` or override flags, `--no-verify` or skipped hooks, broad `#[allow(...)]` / `// swiftlint:disable` / `# noqa`, deleted/ignored/xfail/skipped tests, weakened assertions, or raised thresholds/limits. Fix the underlying code, tests, lint, or file size instead. A genuinely necessary check relaxation requires approval by the repo owner with full justification: STOP and surface it. Use the typed question flags on a blocked declaration when that channel is enabled; never decide autonomously.
"#
}

/// Render the `[editorial-rules]` block for the worker prompt (chore #5).
///
/// Always rendered — even for default-config products — because the baked-in
/// identifier-redaction rules apply to every execution. The optional
/// instructions / template / enforcement sections are only included when the
/// product has non-default editorial configuration (instructions set or
/// template_policy != Off). This matches the acceptance criterion: default-config
/// products get baked-in rules only; configured products get instructions +
/// template + enforcement banner.
fn render_editorial_rules_block(
    editorial_rules: Option<&EditorialRules>,
    pr_template_set: &crate::pr_template::PrTemplateSet,
) -> String {
    let instructions = editorial_rules
        .and_then(|r| r.instructions.as_deref())
        .filter(|s| !s.is_empty());
    let template_policy = editorial_rules.map(|r| r.template_policy.clone()).unwrap_or_default();
    let is_configured = instructions.is_some() || !matches!(template_policy, TemplatePolicy::Off);

    let mut out = String::new();
    out.push_str("[editorial-rules]\n");
    out.push_str("**Editorial rules for PRs / GitHub comments in this product.**\n");
    out.push_str(
        "Apply these rules to every PR title, PR body, PR / issue comment, \
         commit-message body, and merge-conflict note you write for this run.\n\n",
    );
    out.push_str("Baked-in rules (always apply):\n");
    out.push_str(
        "- Do not mention internal run, project or task identifiers in \
         user-facing text. The shapes are `exec_…`, `proj_…`, `task_…`, \
         `chg_…`. Humans on this repo have no context for them.\n",
    );
    out.push_str(
        "- Do not describe the tooling or process that produced the work (the \
         workspace, the worker session, the engine) in user-facing text — humans \
         on this repo have no context for it.\n",
    );
    out.push_str(
        "- When referring to your branch in PR text, say \"this branch\" rather \
         than its full name — the branch name is engine bookkeeping (it associates \
         the PR with its originating execution) and is not meaningful to human \
         reviewers.\n",
    );

    if is_configured {
        if let Some(instr) = instructions {
            out.push_str("\nProduct-specific rules (configured on this product):\n");
            out.push_str(instr.trim_end());
            out.push('\n');
        }

        let policy_label = match template_policy {
            TemplatePolicy::Off => None,
            TemplatePolicy::Advise => Some("Advise"),
            TemplatePolicy::Enforce => Some("Enforce"),
        };
        if let Some(label) = policy_label {
            let template_path = pr_template_set
                .default_template
                .as_ref()
                .map(|t| t.source_path.display().to_string())
                .or_else(|| {
                    let mut stems: Vec<&str> = pr_template_set.named_templates.keys().map(String::as_str).collect();
                    stems.sort();
                    stems
                        .first()
                        .map(|stem| format!(".github/PULL_REQUEST_TEMPLATE/{stem}.md"))
                })
                .unwrap_or_else(|| ".github/PULL_REQUEST_TEMPLATE.md".to_string());
            out.push_str(&format!("\nTemplate policy: {label}: see {template_path}\n"));
            if !pr_template_set.is_empty() {
                out.push_str(
                    "The PR body must follow the structure of the template (rendered below), \
                     regardless of the final-response sectioning rules.\n",
                );
                let has_multiple = pr_template_set.named_templates.len() > 1
                    || (pr_template_set.default_template.is_some() && !pr_template_set.named_templates.is_empty());
                for tmpl in pr_template_set.all_templates() {
                    if has_multiple {
                        out.push_str(&format!("\nTemplate (`{}`):\n", tmpl.source_path.display()));
                    }
                    out.push_str("\n```\n");
                    out.push_str(tmpl.text.trim_end());
                    out.push_str("\n```\n");
                }
            }
        }

        out.push_str("\nEnforcement:\n");
        out.push_str(
            "The engine's PreToolUse hook intercepts `gh pr create`, `gh pr edit`, \
             `gh pr comment`, `gh pr review`, and `gh issue comment` invocations. \
             If your body / title violates a rule, the call is denied or rewritten and \
             you will see feedback. Comply on the first try when you can — denials cost \
             a worker turn.\n",
        );
    }

    out.push_str("[/editorial-rules]\n");
    out
}

/// Directive that warns workers PR creation is terminal: no followup turn is
/// possible after it. Workers must finish all work — including consuming
/// any in-flight reviews they started — BEFORE opening the PR. Incident: a
/// worker opened a PR, then tried to wait for background review subagents
/// and address their findings as followup commits. The engine terminated
/// the worker before the review was consumed. This universal guidance
/// applies to every execution kind and prevents that pattern.
///
/// States the worker's terminal sequence exactly once, in the order it must
/// happen, rather than as several directives that can read as contradicting
/// each other (a prior version literally did: "opening the PR is the LAST
/// thing you do", followed later by "you will not get another turn after
/// `gh pr create` *and* the `boss propose pr-created` call" — two different
/// claims about what the last step is). It also does not claim the engine
/// reaps the worker "immediately after the PR is created": the PR-created
/// hook only stages and arms the URL (`pr_url_capture.rs`); finalization —
/// and the termination that comes with it — happens at the worker's next
/// Stop boundary, not synchronously inside the `gh pr create` call.
///
/// `run_done_proposals_seam_enabled` mirrors `run_done_proposals_seam`: when
/// on, the sequence gains a `{boss} propose done` declaration step after
/// the push and any PR-created declaration, because accepting it finalizes
/// the run synchronously.
///
/// `pr_created_proposals_seam_enabled` mirrors `pr_created_proposals_seam`
/// (design implementation task 12): when on, the sequence gains a `{boss}
/// propose pr-created --url ...` declaration step after the push, since
/// finalization now reads that proposal row first. With both flags `false` this
/// reproduces the pre-migration two-step sequence (just push, then stop).
fn pr_terminal_directive(run_done_proposals_seam_enabled: bool, pr_created_proposals_seam_enabled: bool) -> String {
    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    let cube = boss_engine_worker_bin::WORKER_CUBE_INVOCATION;
    let push_step = format!("open or update the PR with `{cube} pr create` / `{cube} pr update`");
    let mut steps = Vec::new();
    steps.push(push_step);
    if pr_created_proposals_seam_enabled {
        steps.push(format!("declare `{boss} propose pr-created --url ...`"));
    }
    if run_done_proposals_seam_enabled {
        steps.push(format!("declare `{boss} propose done` (see below)"));
    }
    let sequence = steps
        .iter()
        .enumerate()
        .map(|(i, step)| format!("{}. {step}", i + 1))
        .collect::<Vec<_>>()
        .join("\n");
    let terminal_action_sentence = if run_done_proposals_seam_enabled {
        format!(
            "You will NOT get another turn after `{boss} propose done` — that declaration is the \
             terminal action, not an afterthought."
        )
    } else if pr_created_proposals_seam_enabled {
        format!(
            "You will NOT get another turn after `gh pr create` / `{cube} pr create` (or `{cube} \
             pr update` for an existing PR) and the `{boss} propose pr-created --url ...` call \
             that declares it — that declaration IS the terminal action, not an afterthought."
        )
    } else {
        format!(
            "You will NOT get another turn after `gh pr create` / `{cube} pr create` (or `{cube} \
             pr update` for an existing PR) — that is the terminal action, not an afterthought."
        )
    };

    let mut out = String::new();
    out.push_str("\n## Important: PR creation is your terminal act\n\n");
    out.push_str(
        "Everything else in this run happens BEFORE the sequence below. Do this, in order, as \
         your last actions:\n\n",
    );
    out.push_str(&sequence);
    out.push_str("\n\n");
    out.push_str(&format!(
        "{terminal_action_sentence} Do not plan followup commits, do not defer work to \
         \"after the PR\", do not open the PR until every gate, build, test run, review and \
         sub-agent run you started has returned its real result — the PR comes after those \
         results, never in place of them.\n\n"
    ));
    out.push_str("Therefore: finish everything — including consuming any review/self-review findings you started — BEFORE you open the PR. If a background review is still running and you care about its results, wait for it and address all findings FIRST, then open the PR. If you don't intend to wait, don't start the review.\n");
    out
}

/// Worker Stop-boundary escalation/blocker protocol directive. `seam_enabled`
/// mirrors the `worker_signal_proposals_seam` feature flag — the same flag
/// `completion::WorkerCompletionHandler::detect_and_file_worker_signals`
/// reads for the engine's read path, threaded here so the two halves of the
/// migration move together: a worker must never be taught a verb the engine
/// won't yet read proposals-first for, and flipping the flag off must
/// restore the marker-only vocabulary on the prompt side, not just the
/// engine's read side.
///
/// `seam_enabled = true` documents the two sanctioned `"$BOSS_BIN" propose` verbs a
/// worker calls when it cannot proceed unassisted: `effort-escalation` (the
/// work is bigger than estimated) and `blocked` (a human/coordinator
/// decision is needed), plus the `[blocked]` marker retained as a bootstrap
/// fallback of last resort. `"$BOSS_BIN" propose` validates synchronously, so a
/// malformed call fails with a typed error the worker can fix and retry
/// in-run, instead of a marker whose fields are only checked long after the
/// worker could do anything about it. The `[blocked]` marker itself is not
/// deleted — the design keeps it indefinitely as "the channel of last
/// resort, precisely because it must work when the mechanism itself is
/// broken" — but it is documented here as exactly that: a bootstrap
/// fallback, not a second normal-path channel. `[effort-escalation]` has no
/// such carve-out and is not taught here at all; the engine still accepts
/// it as a counted legacy fallback (`crate::worker_escalation`) so a stray
/// marker from an older transcript or a worker that ignores this directive
/// is still surfaced, never silently dropped, but new workers are only ever
/// taught the verb.
///
/// `seam_enabled = false` renders the marker-grammar variant of this
/// directive: both `[effort-escalation]` and `[blocked]` as markers, no
/// `"$BOSS_BIN" propose` mention anywhere. Shared guidance that names no verb
/// (e.g. what makes a reason valid) is carried by both branches. Incident
/// 2026-07-02 (`exec_18b5243e65ff188_2d`) is why the marker syntax is
/// spelled out explicitly rather than left implicit — a worker hit a
/// bazel blocker it could not resolve, did the right thing by stopping
/// instead of pushing broken code, and emitted a bare
/// `[effort-escalation]` line with neither `requested_level` nor `reason`,
/// which the coordinator's documented parser treats as malformed.
///
/// See [`crate::worker_escalation`] for the legacy marker parser and
/// `completion::WorkerCompletionHandler::detect_and_file_worker_signals`
/// for what the engine does with either channel: files a coordinator-visible
/// attention item and pauses the "produce a PR" auto-nudge until it is
/// resolved (a coordinator probe on this run resolves it — see
/// [`crate::work::WorkDb::resolve_worker_signal_attentions_for_execution`]).
pub(crate) fn worker_escalation_protocol_directive(seam_enabled: bool) -> String {
    if !seam_enabled {
        return "\n## If you are blocked or the work is bigger than estimated\n\n\
     Two sanctioned markers, each on its own line in your final response, flag \
     that you need help. Emitting one is always the right move over pushing broken/unvalidated work \
     or idling silently:\n\n\
     - **`[effort-escalation] requested_level=<level> reason=\"<why>\"`** — the assigned work \
     needs more effort than it was classified at. `<level>` is one bareword, one of \
     `trivial|small|medium|large|max`. `<why>` is a double-quoted, one-line reason. Both fields \
     are required. Example:\n\n\
     ```\n\
     [effort-escalation] requested_level=large reason=\"ran into a multi-subsystem race; description didn't mention the engine/app boundary\"\n\
     ```\n\n\
     - **`[blocked] reason=\"<why>\"`** — you cannot proceed without a human \
     decision: a build failure you can't resolve, an ambiguous requirement, conflicting \
     instructions, a missing credential. `<why>` is a double-quoted, one-line reason. Example:\n\n\
     ```\n\
     [blocked] reason=\"bazel build fails with E0583 for a newly added file, survives clean --expunge; need guidance or explicit direction before proceeding\"\n\
     ```\n\n\
     `<why>` must name an external fact — a command that ran and failed (with its output), a \
     missing credential, an instruction that genuinely conflicts with another. Citing the run's \
     own duration, your own context usage, your own decision to stop, or that a required step \
     \"was not completed\" is not a valid reason: none of those are blockers, they are you \
     choosing to stop, and this marker is not a channel for that.\n\n\
     A marker missing `requested_level=`/`reason=\"...\"` is still detected but flagged \
     malformed — include both fields so it's processed automatically instead \
     of by hand. Do NOT stop silently or push code you know is broken to work around a blocker: \
     emit the marker instead. The engine files it as an attention item for a human and \
     pauses the auto-nudge loop for this run until it is acknowledged, so you will not be re-prompted to \
     \"produce a PR\" while a marker is pending.\n"
            .to_string();
    }
    "\n## If you are blocked or the work is bigger than estimated\n\n\
     Two verbs on the `boss` CLI flag that you need help. Calling one is always the \
     right move over pushing broken/unvalidated work or idling silently. Submission is synchronous \
     and validated immediately, so a malformed call fails right away with a typed error you can fix \
     and retry — unlike a marker line, which the engine only reads long after you've moved on:\n\n\
     - **`\"$BOSS_BIN\" propose effort-escalation --level <level> --reason \"<why>\"`** — the assigned work \
     needs more effort than it was classified at. `<level>` is one of \
     `trivial|small|medium|large|max`. Example:\n\n\
     ```\n\
     \"$BOSS_BIN\" propose effort-escalation --level large --reason \"ran into a multi-subsystem race; description didn't mention the engine/app boundary\"\n\
     ```\n\n\
     - **`\"$BOSS_BIN\" propose blocked --reason \"<why>\"`** — you cannot proceed without a \
     human decision: a build failure you can't resolve, an ambiguous requirement, \
     conflicting instructions, a missing credential. Example:\n\n\
     ```\n\
     \"$BOSS_BIN\" propose blocked --reason \"bazel build fails with E0583 for a newly added file, survives clean --expunge; need guidance or explicit direction before proceeding\"\n\
     ```\n\n\
     `--reason` must name an external fact — a command that ran and failed (with its output), a \
     missing credential, an instruction that genuinely conflicts with another. Citing the run's \
     own duration, your own context usage, your own decision to stop, or that a required step \
     \"was not completed\" is not a valid reason: none of those are blockers, they are you \
     choosing to stop, and this call is not a channel for that.\n\n\
     Either call files an attention item for a human immediately and pauses the \"produce a \
     PR\" auto-nudge loop for this run until it is acknowledged, so you will not be re-prompted \
     to \"produce a PR\" while one is pending. Do NOT stop silently or push code you know is broken \
     to work around a blocker: call `\"$BOSS_BIN\" propose` instead.\n\n\
     **Bootstrap fallback only:** if `\"$BOSS_BIN\" propose` itself is unreachable (the mechanism is down, \
     the socket is gone, or you are a remote worker with no local peer to attribute the call to), \
     fall back to a bare `[blocked] reason=\"<why>\"` line on its own line in your final response — \
     the one marker kept specifically because it must still work when the mechanism itself is \
     broken. If the underlying problem is an effort escalation rather than a blocker, state the \
     requested level in the reason (e.g. `[blocked] reason=\"boss propose unreachable; requesting \
     effort escalation to large — <why>\"`) — this bootstrap channel is the only one guaranteed to \
     work when `\"$BOSS_BIN\" propose` itself is down, so it carries both signal kinds rather than teaching \
     a second marker grammar back. Do not use it once `\"$BOSS_BIN\" propose` has already succeeded for this \
     signal; it is a last resort, not a second channel.\n"
        .to_string()
}

/// Validation-failure / gate-exception paragraph for [`run_done_directive`].
/// Built from named pieces chosen by the resolved build system so a Bazel
/// rewording cannot silently leave Bazel commands in a non-Bazel prompt,
/// and an unresolved probe is not collapsed to non-Bazel.
fn run_done_gate_exception(conflict_resolution: bool, bazel_workspace: Option<bool>) -> &'static str {
    match (conflict_resolution, bazel_workspace) {
        (true, Some(true)) => {
            "The merge-correctness pre-push gate is not covered by any unattributable-failure exception. \
             If `bazel build` fails or times out, do NOT push: the merged code MUST COMPILE. \
             A still-red compile is a reason to stop without delivery, not a reason to push, even if the \
             failure looks pre-existing or environmental. Only the full test suite is deferred to CI; \
             a successful `bazel build` and a passing run of the tests affected by the conflicted files are preconditions for this push. Bazel \
             remains the source of truth: do not bypass or weaken checks, and still stop for required \
             approval to relax a check, missing credentials or authorization, genuine instruction \
             conflicts or contradictory requirements."
        }
        (true, Some(false)) => {
            "The merge-correctness pre-push gate is not covered by any unattributable-failure exception. \
             If the repo's documented compile, type-check or test command fails or times out, do NOT push: \
             the merged code MUST compile, type-check, and pass those tests. \
             A still-red command is a reason to stop without delivery, not a reason to push, even if the \
             failure looks pre-existing or environmental. A successful run of those documented commands is \
             a precondition for this push. The repo's own checks remain the source of truth: do not \
             bypass or weaken checks, and still stop for required approval to relax a check, missing \
             credentials or authorization, genuine instruction conflicts or contradictory requirements."
        }
        (true, None) => {
            "The merge-correctness pre-push gate is not covered by any unattributable-failure exception. \
             If the discovered compile, type-check or test command fails or times out, do NOT push: \
             discover the build system on this execution host first, then apply the matching merge-correctness policy. \
             A still-red command is a reason to stop without delivery, not a reason to push, even if the \
             failure looks pre-existing or environmental. A successful run of the matching commands is \
             a precondition for this push. Those checks remain the source of truth: do not \
             bypass or weaken checks, and still stop for required approval to relax a check, missing \
             credentials or authorization, genuine instruction conflicts or contradictory requirements."
        }
        (false, Some(true)) => {
            "For validation failures, this is a narrow exception to the earlier gate/stop rules, including \
             the pre-push Bazel gate: a failing gate warrants stopping without delivery only when it is \
             reproducible AND attributable to your change — fix it; if attribution remains unresolved, \
             the failure still stands. A Bazel test TIMEOUT result, a full-suite failure that passes in \
             isolation, or a failure in untouched code is not by itself a reason to stop or to refuse the push: retry the \
             specific Bazel target (two or three attempts maximum), and if it keeps failing, check whether \
             it reproduces on an unmodified base revision. Separately, a shell-timeout of `bazel` or `checkleft run` is \
             not a reason to rerun the same command under the same cap — keep polling a still-running \
             command instead, and do not wrap those commands in `timeout`. You MAY push despite a still-red target, and \
             declare `delivered`, only with evidence that the failure is pre-existing or environmental (a \
             base reproduction, a passing rerun/isolation run, or a concrete code-path argument showing why \
             your change cannot cause it), recording the target, failure, attempts and evidence in the \
             PR body; merely calling it flaky is not evidence. Bazel remains the source of truth: do not \
             bypass or weaken checks, and still stop for required approval to relax a check, missing \
             credentials or authorization, genuine instruction conflicts or contradictory requirements."
        }
        (false, Some(false)) => {
            "For validation failures, this is a narrow exception to the earlier gate/stop rules, including \
             the pre-push build gate: a failing gate warrants stopping without delivery only when it is \
             reproducible AND attributable to your change — fix it; if attribution remains unresolved, \
             the failure still stands. A test TIMEOUT result, a full-suite failure that passes in \
             isolation, or a failure in untouched code is not by itself a reason to stop or to refuse the push: retry the \
             specific failing command (two or three attempts maximum), and if it keeps failing, check whether \
             it reproduces on an unmodified base revision. Separately, a shell-timeout of a build, test or `checkleft run` command is \
             not a reason to rerun the same command under the same cap — keep polling a still-running \
             command instead, and do not wrap those commands in `timeout`. You MAY push despite a still-red target, and \
             declare `delivered`, only with evidence that the failure is pre-existing or environmental (a \
             base reproduction, a passing rerun/isolation run, or a concrete code-path argument showing why \
             your change cannot cause it), recording the target, failure, attempts and evidence in the \
             PR body; merely calling it flaky is not evidence. The repo's own checks remain the source of truth: do not \
             bypass or weaken checks, and still stop for required approval to relax a check, missing \
             credentials or authorization, genuine instruction conflicts or contradictory requirements."
        }
        (false, None) => {
            "For validation failures, this is a narrow exception to the earlier gate/stop rules, including \
             the pre-push build gate: a failing gate warrants stopping without delivery only when it is \
             reproducible AND attributable to your change — fix it; if attribution remains unresolved, \
             the failure still stands. A test TIMEOUT result, a full-suite failure that passes in \
             isolation, or a failure in untouched code is not by itself a reason to stop or to refuse the push: retry the \
             specific failing command (two or three attempts maximum), and if it keeps failing, check whether \
             it reproduces on an unmodified base revision. Separately, a shell-timeout of a build, test or `checkleft run` command is \
             not a reason to rerun the same command under the same cap — keep polling a still-running \
             command instead, and do not wrap those commands in `timeout`. You MAY push despite a still-red target, and \
             declare `delivered`, only with evidence that the failure is pre-existing or environmental (a \
             base reproduction, a passing rerun/isolation run, or a concrete code-path argument showing why \
             your change cannot cause it), recording the target, failure, attempts and evidence in the \
             PR body; merely calling it flaky is not evidence. The checks you discovered on this execution host remain the source of truth: do not \
             bypass or weaken checks, and still stop for required approval to relax a check, missing \
             credentials or authorization, genuine instruction conflicts or contradictory requirements."
        }
    }
}

/// Terminal run-done declaration directive — the worker-facing half of the
/// `run_done_proposals_seam` migration. `seam_enabled` mirrors the flag the
/// engine's read path checks; with it off this contributes nothing, keeping
/// the prompt at today's baseline.
///
/// Emitted for **every** execution kind, unlike every other seam directive,
/// because revisions, CI fixes, conflict resolutions and reviewer passes all
/// terminate without creating anything the engine can point at — precisely
/// the runs whose ending was previously guessed at.
///
/// The declaration ends the run synchronously the instant it is accepted
/// (`completion::run_done_declaration` finalizes it at submit, no turn
/// boundary needed) — the worker gets no turn after the call commits, not
/// even to see the response. It must therefore come *after* the push, as
/// the very last tool call of the run: declaring first would end the run
/// before the push ever happens (see [`pr_terminal_directive`]). And not
/// declaring is no shortcut to being left alone: the wording states the
/// real consequence — held, then asked, then failed visibly, never
/// quietly successful.
///
/// `worker_signal_seam_enabled` mirrors `worker_signal_proposals_seam`.
/// Teaching `"$BOSS_BIN" propose blocked` is that flag's job (see
/// [`worker_escalation_protocol_directive`]); this directive must not
/// teach the verb when that flag is off, even if `run_done_proposals_seam`
/// is on — the two flags are independently defaulted off, and a worker
/// must never be taught a verb the engine won't yet read proposals-first
/// for. The `propose done` verb itself remains gated only on `seam_enabled`.
///
/// `conflict_resolution` is true when this prompt also carries a
/// conflict-resolution merge-correctness gate (Bazel or non-Bazel). That
/// gate is an absolute compile-or-do-not-push stop and never receives the
/// unattributable-failure exception; the closing paragraph here must not
/// read as overriding it.
/// The marker fallback (`worker_signal_seam_enabled` off) must also not
/// claim a `[blocked]` marker records synchronously: that parser runs only
/// at the Stop boundary (`completion::stop`), never from
/// `finalize_declared_run_done`, so a marker emitted immediately before
/// this terminal call is lost. The mixed-flag path therefore stores the
/// blocker in `--summary` instead.
///
/// `standard_worker` is true when
/// [`crate::worker_setup::worker_kind_for_execution`] maps this execution to
/// [`crate::worker_setup::WorkerKind::Standard`]. Question flags
/// (`--question` / `--explanation`) and the pointer to the generated-rules
/// writing contract are Standard-only: that contract lives in Standard
/// workers' rules, and Reviewer / Triage / AnswerAgent / ReviewGuide
/// workers cannot file those questions. Non-standard fallbacks of this
/// generic composer (a PrReview without a PR URL, an AutomationTriage
/// without an automation row) still get `propose done`.
pub(crate) fn run_done_directive(
    seam_enabled: bool,
    worker_signal_seam_enabled: bool,
    conflict_resolution: bool,
    standard_worker: bool,
    bazel_workspace: Option<bool>,
) -> String {
    if !seam_enabled {
        return String::new();
    }
    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    let (blocked_file, blocked_while_continuing) = if worker_signal_seam_enabled {
        let question_carve_out = if standard_worker {
            ", unless the declaration carries a question as described below"
        } else {
            ""
        };
        (
            format!(
                "File `{boss} propose blocked --reason \"...\"` alongside it (before this call){question_carve_out}"
            ),
            format!("`{boss} propose blocked --reason \"...\"` alone records"),
        )
    } else {
        (
            "Put the blocker reason in this call's `--summary` (a `[blocked] reason=\"...\"` marker \
             emitted immediately before this call is never parsed — the marker is Stop-boundary-only)"
                .to_string(),
            "a `[blocked] reason=\"...\"` marker is parsed only at the Stop boundary (when the turn \
             ends without a terminal `propose done`) and records"
                .to_string(),
        )
    };
    let gate_exception = run_done_gate_exception(conflict_resolution, bazel_workspace);
    let operator_question_block = if standard_worker {
        let question_companion = if worker_signal_seam_enabled {
            format!(
                " A declaration that carries a question is its own blocker record: do NOT also file \
                 `{boss} propose blocked`, because that raises a separate attention item the answer never clears."
            )
        } else {
            String::new()
        };
        format!(
            "When delivery requires a human decision, attach one specific Yes/No question to that blocked declaration. Write the labelled explanation to a file first, then pass `--explanation-file <path>` on a single line (`--explanation-file -` or `--explanation -` reads stdin). Inline `--explanation` is accepted when the command can contain newlines; some PreToolUse guards reject any command string that contains a newline, even inside quotes.\n\n\
     ```\n\
     {boss} propose done --outcome blocked --summary \"<blocker>\" --question \"Approve switching the retry to exponential backoff?\" --answer-type yes-no --explanation-file /tmp/explanation.txt\n\
     ```\n\n\
     Say in plain words what is blocked and what each answer will do; put check names and numbers in Details. \"Can I proceed?\" is not specific enough. Put the justification in the explanation file, not the question.{question_companion} One question per run: ask the most blocking decision and disclose any further decisions in the explanation. The run waits durably for the answer. Yes records the approval and redispatches. No records the declined path (granting no authorization) and redispatches so the next worker takes it. Both Yes and No must name an actionable path the engine or the next worker will take; \"No = remain blocked\" is not a real choice. If there is only one viable path, do not ask; proceed, or report the blocker without a question.\n\n\
     Follow the question-writing contract in the generated worker rules.\n\n\
     **When the decision is a choice among several options rather than approve/decline, use `--answer-type multiple-choice`.** Pass two to six short, distinct, single-line labels with `--choices` and pair every option with `--dispositions <resume|archive|park>` in the same order (`resume` records the chosen option and resumes work; `archive` and `park` are executed directly by the engine when the repo owner selects them, never inferred from label wording; cards with missing or other dispositions are rejected). Use `--question` for the decision itself and an explanation with only `Context:` (say what each option leads to), `Recommendation:` and optional `Details:` — no `Yes:` or `No:` sections, which are rejected for this type. Never use `yes-no` to ask whether to archive or park this item. Example:\n\n\
     ```\n\
     {boss} propose done --outcome blocked --summary \"<blocker>\" --question \"Which rollout should the migration use?\" --answer-type multiple-choice --choices \"Gradual\" \"All at once\" --dispositions resume resume --explanation-file /tmp/explanation.txt\n\
     ```\n\n\
     The same one-question-per-run rule applies. The chosen label is recorded verbatim and the task restarts in the preserved workspace; your next run's task description ends with a `## Recorded answer` section naming the question and the chosen option. Act on that choice; it grants no authorization beyond the decision itself.\n\n\
     **When your task cannot finish until another PR lands first, ask to create a prerequisite task instead of a plain Yes/No.** Example: a CI-fix revision finds that a pre-existing test fixture races retention cleanup; that needs its own fix on main before the PR's CI can go green, and it is out of scope for you. Do not file a plain blocker, a plain yes/no question or `followup-task` for that case. Propose that work as its own task:\n\n\
     ```\n\
     {boss} propose done --outcome blocked --summary \"<blocker>\" --answer-type create-prerequisite-task --prerequisite-name \"<short task name>\" --prerequisite-brief \"<self-contained description>\" --explanation-file /tmp/explanation.txt\n\
     ```\n\n\
     The description must stand alone: the prerequisite becomes a separate task that a different worker picks up cold, seeing only that description. Name the files, the failure and its evidence, and what done looks like; never refer to \"this task\", \"above\", or your own session. Do not pass `--question` — the engine words it for the repo owner (\"Create prerequisite task '<name>'? This task will wait for it.\"). The repo owner still answers Yes or No. Yes creates the task in this product (or, if an equivalent open task already exists, links to it instead), makes your task depend on it, appends a dated note to your task description, and redispatches your task once the prerequisite is done. No records the declined path (granting no authorization) and redispatches so the next worker takes it. `{boss} propose followup-task` remains only the non-blocking path for nice-to-have work later. The one-question-per-run rule applies here too.\n\n\
     **When that work already belongs to an existing open task** (for example one that owns an open PR), ask to wait for that task instead of creating a duplicate. Pass `--answer-type link-prerequisite-task` with `--prerequisite-pr` (a GitHub URL, `owner/repo#n`, or PR number) and/or `--prerequisite-id` (the canonical or friendly task id). The engine resolves the task from that id or PR; it never matches by name. Do not pass `--question` — the engine words it after it resolves the task (\"Wait for '<name>'? This task will wait for it.\"). Yes adds a dependency on that task and parks this one until it is done. No records the declined path and redispatches. Keep `--answer-type create-prerequisite-task` only when no existing open task owns the work. If a create request names a PR that already belongs to another open task, the engine stores a link question instead.\n\n\
     ```\n\
     {boss} propose done --outcome blocked --summary \"<blocker>\" --answer-type link-prerequisite-task --prerequisite-pr \"<github-pr>\" --explanation-file /tmp/explanation.txt\n\
     ```\n\n\
     **When the change would exceed the `change/file-count` limit, stop adding scope and report a proposed split through the proposal below.** Estimate the file count early from the target repo's documented per-change costs, not the number of deliverables; check the footprint once the shape is clear and again before final validation. Describe what lands in this PR and what becomes a prerequisite or follow-up along capability boundaries. Recommend **Split** by default; recommend **Bypass limit** only for the unsplittable cases named in the target repo's `CHECKS.yaml` (in spinyfin/mono, coordinated renames and generated trees). Use the existing proposal: ask the split-vs-bypass question — both answers act. State the projected upper-bound file count of the single-PR change, the limit, and the proposed split's PR boundaries. `--file-count` records the projected upper bound. Checkleft does not enforce the approved count: before pushing, compare the non-deleted file count from `jj diff --stat` against the PR base with the approved bound, and ask again if it is over. Use a free-form bypass reason without a numeric prefix, citing the recorded answer and date. This is not a Yes/No question: the repo owner sees two buttons named for the actions, Split and Bypass limit, and `--explanation` uses `Split:` and `Bypass limit:` sections instead of `Yes:` and `No:`. Split creates the first coherent capability as a prerequisite (a standalone description of that first PR, split along a capability boundary); this task delivers the remainder once that PR has merged. Bypass limit authorizes a file-count exception for this PR only, records that approval, and redispatches so the next worker finishes in one PR by putting `BYPASS_CHANGE_FILE_COUNT=Split-vs-bypass question answered Bypass limit by the repo owner on <date>; one-PR exception for this PR only` in the commit description. Never apply that bypass without the recorded authorization. It does not relax any other check. Do not file a plain blocker, a plain yes/no question or `followup-task` for an over-limit change. **Revisions re-check the footprint:** re-run `checkleft run` before every push. If addressing review would push the PR past the limit or a previously approved bound, stop adding scope, finish the in-scope work that fits, and report the proposed split through the same proposal, recommending Split; never silently grow the PR. An earlier approval covers only the file count it was given.\n\n\
     ```\n\
     {boss} propose done --outcome blocked --summary \"<blocker>\" --answer-type create-prerequisite-task --prerequisite-name \"<first PR title>\" --prerequisite-brief \"<self-contained description of that first PR>\" --file-count <n> --file-count-limit <limit> --explanation-file /tmp/explanation.txt\n\
     ```\n\n\
     Before asking, check the task description for recorded approval of the requested action or an `## Recorded answer` section. If it already grants the authorization or makes the decision needed, proceed and cite it in the PR body. Do not ask for decisions you are allowed to make, or use questions to hand back work that is merely hard. The answer authorizes exactly the question; it does not disable or bypass any check beyond what that question asked.\n\n"
        )
    } else {
        String::new()
    };
    let superseded_ask_hint = if standard_worker {
        " To request that approval first, declare `--outcome blocked --answer-type yes-no --superseded-by <PR>` with `--question` and `--explanation-file`."
    } else {
        ""
    };
    format!(
        "\n## Declaring your run finished\n\n\
     When your run is over, say so — as the ABSOLUTE LAST thing you do:\n\n\
     ```\n\
     {boss} propose done --outcome <delivered|no-changes-needed|blocked> --summary \"<one line>\"\n\
     ```\n\n\
     **An accepted `delivered` or `blocked` declaration ends your run** — the engine tears your pane \
     down, with no turn after it, not even to see the response. Finish every other thing first, \
     including opening or updating the PR; only declare once nothing is left to do.\n\n\
     Pick the outcome that is true:\n\n\
     - `delivered` — the deliverable exists (you opened or pushed to the PR, wrote the review, \
     posted the reply). If you closed the bound PR as superseded with approval, also pass \
     `--superseded-by <PR>` (URL, `owner/repo#N`, `#N`, or PR number) so the engine records \
     a non-merged completion instead of treating the closed PR as a failure.{superseded_ask_hint}\n\
     - `no-changes-needed` — you verified there was nothing to produce. End your turn after submitting; \
     the engine checks command evidence at that boundary. If refused, verify again and redeclare.\n\
     - `blocked` — a genuine external blocker or mandated approval stop prevents delivery. This fails \
     the execution, releases its resources, and records the explanation on the task; it does not \
     park a live worker or automatically retry the same attempt. Fix recoverable failures first. \
     Never relax a repository check without approval. Include the exact failed command, missing \
     credential, or decision needed in the summary. {blocked_file} so the blocker itself is \
     recorded, not just the fact that you stopped.\n\n\
     {operator_question_block}\
     {gate_exception}\n\n\
     To flag a concern while continuing, {blocked_while_continuing} the blocker and pauses the \
     nudge loop; it does NOT end the run. Only `{boss} propose done --outcome blocked` ends the \
     run, releases the slot and lease, and parks the row for a human.\n\n\
     If you simply stop without declaring, you are not left alone: the engine holds the run open \
     while it can see you working, then asks you once whether you are finished, then fails the attempt \
     with a visible diagnostic. That is worse for you and for the human than \
     one command.\n"
    )
}

/// `[deferred-scope]` marker protocol directive (root-caused to PR #765).
/// A worker that deliberately narrows its own scope — delivers part of the
/// brief and consciously defers a piece of it, rather than merely running
/// out of turns — had no sanctioned way to record that decision: task
/// completion is binary (PR merged => done) and nothing reconciles
/// delivered scope against the brief. The PR #765 worker wired part
/// of a feature, deferred the rest because it needed new data plumbing, and
/// wrote "I've filed it as a followup" in the PR body — workers cannot file
/// anything, so the remainder silently died until an operator noticed weeks
/// later. This directive gives deferred scope a parseable channel mirroring
/// `[effort-escalation]`'s grammar; see [`crate::deferred_scope`] for the
/// parser and
/// `completion::WorkerCompletionHandler::detect_and_record_deferred_scope`
/// for what the engine does with it: appends a durable audit line to the
/// work item's description and files a coordinator-visible attention item.
///
/// `seam_enabled` mirrors the `deferred_scope_proposals_seam` feature flag —
/// the same flag
/// `completion::WorkerCompletionHandler::detect_and_record_deferred_scope`
/// reads for the engine's read path, threaded here so the two halves of the
/// migration move together (following the
/// recipe [`worker_escalation_protocol_directive`] established): a worker
/// must never be taught the `"$BOSS_BIN" propose deferred-scope` verb when the
/// engine won't yet read proposals-first for it, and flipping the flag off
/// must restore today's marker-only directive exactly.
///
/// `seam_enabled = false` reproduces the pre-migration directive verbatim.
/// `seam_enabled = true` instructs `"$BOSS_BIN" propose deferred-scope` instead —
/// unlike `[blocked]`, the `[deferred-scope]` marker has no bootstrap-
/// fallback carve-out (design §"Failure semantics": only `[blocked]` is
/// retained indefinitely), so the seam-enabled directive teaches the verb
/// only; the engine still accepts a stray legacy marker as a counted
/// fallback (see [`crate::deferred_scope`]).
pub(crate) fn deferred_scope_directive(seam_enabled: bool) -> String {
    if !seam_enabled {
        return "\n## If you deliver less than the task asks: declare the gap\n\n\
     If you consciously decide to narrow scope — implement part of what was asked and \
     deliberately leave a piece undone (it needs plumbing/data/access this run doesn't have, \
     it's a genuinely separate concern, etc.) rather than doing it — emit one line per deferred \
     item in your final response:\n\n\
     ```\n\
     [deferred-scope] summary=\"<what you did not deliver>\" reason=\"<why you deferred it>\"\n\
     ```\n\n\
     Both fields are double-quoted and required. Example:\n\n\
     ```\n\
     [deferred-scope] summary=\"wiring for the third data source\" reason=\"needs a new ingestion pipeline; out of scope for this wiring-only change\"\n\
     ```\n\n\
     Do NOT write \"filed as a followup\", \"tracked separately\", or similar in your PR body or \
     summary as a substitute — you have no ability to file or track anything, that sentence would \
     simply be false, and the deferred work will be silently lost with no record. The \
     `[deferred-scope]` marker is the channel that actually creates one: it is recorded against \
     this task and surfaced to a human, who decides whether to spin up a followup or accept the \
     gap. This is distinct from the followups mechanism above, which proposes brand-new \
     out-of-scope work you noticed — use `[deferred-scope]` specifically for work the task asked \
     for that you did not deliver.\n\n\
     **The marker is the only sanctioned channel for declaring deferred scope — prose is not \
     enough.** If your PR body, a summary section, or your final response says anything that \
     states or implies narrowed scope — \"deferred\", \"not included in this PR\", \"left for a \
     future task\", \"out of scope for now\", a \"## Deferred\" heading, or similar — every item \
     it names MUST also have a matching `[deferred-scope]` line in your final response. A prose \
     deferral section with no matching markers is a protocol violation: reviewers are instructed \
     to flag it, and it will be flagged. A \"## Deferred\" section in the PR body is fine as \
     human-readable prose, but only in addition to the markers, never instead of them — the \
     marker costs one line and is parsed even if malformed, so there is no excuse to skip it.\n"
            .to_string();
    }
    "\n## If you deliver less than the task asks: declare the gap\n\n\
     If you consciously decide to narrow scope — implement part of what was asked and \
     deliberately leave a piece undone (it needs plumbing/data/access this run doesn't have, \
     it's a genuinely separate concern, etc.) rather than doing it — call `\"$BOSS_BIN\" propose \
     deferred-scope` once per deferred item, during the run:\n\n\
     ```\n\
     \"$BOSS_BIN\" propose deferred-scope --summary \"<what you did not deliver>\" --reason \"<why you deferred it>\"\n\
     ```\n\n\
     Both flags are required. Example:\n\n\
     ```\n\
     \"$BOSS_BIN\" propose deferred-scope --summary \"wiring for the third data source\" --reason \"needs a new ingestion pipeline; out of scope for this wiring-only change\"\n\
     ```\n\n\
     Submission is synchronous and validated immediately — a malformed call fails right away with \
     a typed error you can fix and retry, unlike a marker line the engine only reads long after \
     you've moved on. Do NOT write \"filed as a followup\", \"tracked separately\", or similar in \
     your PR body or summary as a substitute for calling this — you have no other way to file or \
     track anything, that sentence would simply be false. `\"$BOSS_BIN\" propose deferred-scope` is the \
     channel that actually creates a durable record: it is recorded against this task and \
     surfaced to a human, who decides whether to spin up a followup or accept the gap. This is \
     distinct from the followups mechanism above, which proposes brand-new out-of-scope work you \
     noticed — use `\"$BOSS_BIN\" propose deferred-scope` specifically for work the task asked for that \
     you did not deliver.\n\n\
     **The verb is the only sanctioned channel for declaring deferred scope — prose is not \
     enough.** If your PR body, a summary section, or your final response says anything that \
     states or implies narrowed scope — \"deferred\", \"not included in this PR\", \"left for a \
     future task\", \"out of scope for now\", a \"## Deferred\" heading, or similar — every item \
     it names MUST also have a matching `\"$BOSS_BIN\" propose deferred-scope` call. A prose deferral \
     section with no matching proposal is a protocol violation: reviewers are instructed to flag \
     it, and it will be flagged. A \"## Deferred\" section in the PR body is fine as human-\
     readable prose, but only in addition to the proposal calls, never instead of them.\n"
        .to_string()
}

/// Sanctioned no-op completion directive. A `chore_implementation`
/// / `task_implementation` worker sometimes investigates and finds the work
/// is *already done* — the change is already on `main`, so `jj diff -r @` is
/// empty and there is nothing to commit/push/open a PR for. That is a
/// legitimate success, not a failure. Before this directive the worker was
/// told only to "stop and explain", and the engine's Stop-boundary handler
/// then read the empty branch as "stopped without producing a PR" and nudged
/// it to `gh pr create` — the two instructions were in direct conflict and
/// the worker churned against the nudge until the breaker parked it.
///
/// This block reframes the already-done empty-diff case as a success and
/// gives the worker an unambiguous terminal signal: declare
/// `propose done --outcome no-changes-needed` and stop. The engine accepts
/// that declaration (combined with a genuinely empty contribution — no PR
/// pushed, none bound) as a clean terminal and closes the task as done
/// WITHOUT a PR, sending no nudge. The typed declaration is the *only*
/// sanctioned way to signal this; a worker that simply stops without it is
/// still nudged, so this must NOT be used to bail out of work that is merely
/// hard or blocked.
///
/// Emitted regardless of `run_done_proposals_seam`: that flag gates the
/// broader "Declaring your run finished" section, but the engine reads the
/// no-op declaration's durable stamp unconditionally, so the verb must always
/// be taught here.
fn no_op_completion_directive(seam_enabled: bool) -> String {
    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    let blocked_pointer = if seam_enabled {
        "call `\"$BOSS_BIN\" propose blocked --reason \"...\"` instead"
    } else {
        "emit a `[blocked] reason=\"...\"` marker instead"
    };
    let mut out = String::new();
    out.push_str("\n## If the work is already done: signal a sanctioned no-op\n\n");
    out.push_str(
        "Run `jj diff -r @` before you conclude. If the diff is empty because the work is ALREADY \
         DONE — the change is already present on `main` (e.g. another PR landed it), and there is \
         genuinely nothing left to change — that is a legitimate, SUCCESSFUL outcome, not a \
         failure.\n\n",
    );
    out.push_str(&format!(
        "In that case, do NOT commit, push, or open a PR, and do NOT push an empty/no-op PR to \
         manufacture a deliverable. Instead, declare the no-op as the very last thing you do:\n\n\
         ```\n\
         {boss} propose done --outcome no-changes-needed --summary \"<what you verified>\"\n\
         ```\n\n\
         The engine closes the task as already-done — no PR is required and you will not be \
         nudged to produce one. Prose alone (a final message saying the work is done) is not a \
         signal the engine can act on.\n\n"
    ));
    out.push_str(&format!(
        "This replaces the generic \"stop and explain what went wrong\" for the already-done case: \
         an empty diff because the work is done is a success terminal, not an error. Do NOT declare \
         `no-changes-needed` to abandon work you simply found hard or are blocked on — if you are \
         blocked, {blocked_pointer} (see \"If you are blocked or the work is bigger than estimated\" \
         above), and the engine will route it for a human to look at without nudging you to produce a PR.\n"
    ));
    out
}

/// Revision-flavoured counterpart to [`no_op_completion_directive`]. A
/// `revision_implementation` worker is dispatched to address a specific
/// review finding on an already-open PR, not to produce a fresh diff
/// against `main` — so the primary-implementation directive's "if `jj diff`
/// is empty because the work is already on `main`" framing does not apply
/// here. A revision that genuinely concluded the finding needed no code
/// change must have an honest, typed way to say so; otherwise it could only
/// decline and stop, which the Stop-boundary handler then read as "did not
/// contribute" and nudged forever.
///
/// This directive keys the declaration on the DISPATCHED FINDING, not on an
/// empty `jj diff`: after actually investigating, if the finding this
/// revision was dispatched for turns out to need no code change (e.g. it
/// was already fixed by a sibling commit, or the finding was itself
/// mistaken), `propose done --outcome no-changes-needed` is the sanctioned
/// way to say so. Always appended for every revision, independent of
/// conflict/CI-remediation framing, because the engine's
/// `worker_signalled_no_op` check is itself unconditional on
/// `revision_implementation` executions.
fn revision_no_op_completion_directive(seam_enabled: bool) -> String {
    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    let cube = boss_engine_worker_bin::WORKER_CUBE_INVOCATION;
    let blocked_pointer = if seam_enabled {
        "call `\"$BOSS_BIN\" propose blocked --reason \"...\"` instead"
    } else {
        "emit a `[blocked] reason=\"...\"` marker instead"
    };
    let mut out = String::new();
    out.push_str("\n## If the finding needs no code change: signal a sanctioned no-op\n\n");
    out.push_str(
        "This revision was dispatched to address a specific review finding. If, after actually \
         investigating it, you conclude the finding needs NO code change — it was already fixed \
         by another commit, or the finding was itself mistaken — that is a legitimate outcome, but \
         it must be stated explicitly, not just implied by stopping without a push.\n\n",
    );
    out.push_str(&format!(
        "In that case, the mandatory rebase still applies. If it changed the head, validate with the full pre-push build and test gate and \
         publish the rebased head with `{cube} pr update --branch <parent-branch-name>` without \
         adding a commit. The no-op declaration is rejected unless GitHub reports `MERGEABLE`. \
         Do NOT push an empty or cosmetic commit to manufacture a diff. Instead, \
         explain in your final response exactly why the finding needs no change, then declare the \
         no-op as the very last thing you do:\n\n\
         ```\n\
         {boss} propose done --outcome no-changes-needed --summary \"<why the finding needs no change>\"\n\
         ```\n\n\
         The engine recognizes this declaration (combined with no new commit on the parent PR) as \
         a declared no-op: it closes this revision without a nudge loop, and files a human-visible \
         record that the finding was declined rather than fixed, so a human can judge whether that \
         was right.\n\n",
    ));
    out.push_str(&format!(
        "Do NOT declare `no-changes-needed` to abandon a finding you simply find hard, ambiguous, \
         or are blocked on — if you are blocked, {blocked_pointer} (see \"If you are blocked or the \
         work is bigger than estimated\" above). This declaration is specifically for a finding you \
         have determined, after investigation, requires no code change.\n",
    ));
    out
}

/// Required (not optional) structured-output instruction for
/// `design_postmortem` tasks: uncompleted work the review surfaces —
/// scope claimed but not delivered, a handoff that fell through (e.g. a
/// wire field shipped backend-side whose frontend consumption was never
/// done), or work the design promised that no task ever owned — must
/// become real follow-up tasks, not just a mention in the doc. A prior
/// engine feature found that free-text "filed as a follow-up" claims in
/// worker PR bodies had a 100% miss rate because no write path for them
/// ever existed; this artifact IS that write path, so it is mandatory: the
/// engine (`postmortem_followups::reconcile_postmortem_followups`) treats
/// a missing file as an error, not as "found nothing."
fn postmortem_followups_emission_block(output_path: &str) -> String {
    let mut out = String::new();
    out.push_str("\n## Required: report uncompleted work surfaced by this review\n\n");
    out.push_str(
        "While reviewing the project's PRs against the design doc, you may find work the design promised but that no task ever delivered — scope a task claimed but didn't finish, a handoff that fell through (e.g. a backend field shipped with no frontend consumption), or a gap between plan and as-built reality that needs its own follow-up task. This is DIFFERENT from documenting what shipped in the doc itself: these are gaps that need NEW work scheduled.\n\n",
    );
    out.push_str(&format!(
        "You MUST **write** a JSON array to this exact file (also exported as `$BOSS_STRUCTURED_OUTPUT`) before finishing, even if the array is empty:\n\n`{output_path}`\n\nThis path is outside the repo/workspace, so it never pollutes your PR. Omitting the file entirely is treated by the engine as an error, not as \"no findings\" — writing `[]` is how you report that you found no uncompleted work. Each array element is an object with all three fields **required**:\n",
    ));
    out.push_str("- `name` (required): a short, specific task title.\n");
    out.push_str("- `description` (required): what the task needs to deliver.\n");
    out.push_str(
        "- `evidence` (required): the concrete signal that this work is genuinely missing — a PR number, a code/doc reference, a specific gap you observed. Not a vague impression.\n\n",
    );
    out.push_str(
        "File contents example (non-empty):\n\n```json\n[{\"name\": \"Wire the frontend to the new export field\", \"description\": \"PR #142 added `export_format` to the API response but no UI consumes it.\", \"evidence\": \"grep for export_format in app-macos/Sources shows zero references; design doc \\u00a74 calls for a format picker.\"}]\n```\n\n",
    );
    out.push_str("File contents example (nothing found):\n\n```json\n[]\n```\n\n");
    out.push_str(
        "The engine creates a real task in this project for every entry — these are NOT proposals a human reviews first, so only include genuine gaps you have concrete evidence for, never speculative or restated-scope items.\n",
    );
    out
}

/// Followups emission instruction (design:
/// `tools/boss/docs/designs/attentions.md`, "Creation pipeline";
/// `worker-proposal-api-replace-fragile-worker-to-engine-seams.md`). Appended to the implementation-worker directive:
/// a worker that notices concrete, out-of-scope follow-on work near task
/// completion surfaces it for the human.
///
/// `seam_enabled` mirrors the `followup_proposals_seam` feature flag — the
/// same flag `crate::completion::pr_transition`'s followups block reads for
/// the engine's read path, threaded here so the two halves of the migration
/// move together: a worker must never be taught a verb the engine won't yet
/// read proposals-first for, and flipping the flag off must restore today's
/// behavior exactly, prompt included.
///
/// `seam_enabled = false` reproduces the pre-migration directive verbatim:
/// **write** a JSON array to the engine-owned artifact at `output_path` (see
/// [`crate::structured_output`]) — the engine reads + schema-validates that
/// file at completion and upserts a followup group keyed to this task — with
/// a `FOLLOWUPS:` fenced-JSON sentinel in the final message kept as a
/// transitional fallback (and to keep remote workers working until the
/// artifact is fetched cross-host).
///
/// `seam_enabled = true` instructs `"$BOSS_BIN" propose followup-task` instead: one
/// call per follow-up, during the run, not batched into an end-of-run
/// artifact. Submission is synchronous — a malformed call fails right away
/// with a typed error the worker can fix and retry, unlike an artifact/
/// sentinel the engine only reads long after the worker has moved on — and
/// it upserts into the same `followup` attention group visible to the human
/// immediately, not just at completion. Because `followup_task` proposals
/// stay `Gated` (task creation always needs the human batch-accept gesture),
/// the directive carries the same "proposed, not filed" phrasing discipline
/// [`deferred_scope_directive`] teaches: a PR body may reference a proposal
/// only as "proposed follow-up `prp_…`", never "filed as a followup" — the
/// worker has no write path to an actual task, so that claim would be false
/// regardless of which channel emitted it.
fn followups_emission_block(output_path: &str, seam_enabled: bool) -> String {
    if !seam_enabled {
        let mut out = String::new();
        out.push_str("\n## Optional: surface follow-on work as followups\n\n");
        out.push_str(
            "If, while completing this task, you noticed concrete follow-on work worth filing — a separate bug, a needed refactor, a missing test, a docs gap — that is OUT OF SCOPE for this PR, you may surface it for the human. This is OPTIONAL: only include genuine, actionable proposals, never invent work to fill it, and never list the change you just made.\n\n",
        );
        out.push_str(&format!(
            "If (and only if) you have followups, **write** a JSON array of them to this exact file (also exported as `$BOSS_STRUCTURED_OUTPUT`):\n\n`{output_path}`\n\nThis path is outside the repo/workspace, so the manifest never pollutes your PR. Each array element is an object:\n",
        ));
        out.push_str("- `proposed_name` (required): a short task title.\n");
        out.push_str("- `proposed_description` (required): one paragraph of scope.\n");
        out.push_str("- `proposed_effort` (optional): one of `trivial` | `small` | `medium` | `large` | `max`.\n");
        out.push_str("- `proposed_work_kind` (optional): one of `task` | `chore` | `project` (defaults to `task`).\n");
        out.push_str("- `rationale` (optional): why it is worth doing.\n\n");
        out.push_str("File contents example:\n\n```json\n[{\"proposed_name\": \"Add retry/backoff to the X client\", \"proposed_description\": \"The X client fails hard on transient 5xx; add bounded retry with jitter.\", \"proposed_effort\": \"small\", \"proposed_work_kind\": \"task\", \"rationale\": \"Observed flakes during this task.\"}]\n```\n\n");
        out.push_str("Do NOT write the file at all if you have no followups — an absent file means \"no followups\", which is the normal case. Writing it does not block this PR — it just files proposals for the human to review.\n\n");
        out.push_str("As a fallback only (e.g. if the file write is unavailable), you may instead append — after your `## Open Questions` section — a line containing exactly `FOLLOWUPS:` immediately followed by a fenced ```json code block holding the same JSON array.\n");
        return out;
    }
    let mut out = String::new();
    out.push_str("\n## Optional: surface follow-on work as followups\n\n");
    out.push_str(
        "If, while completing this task, you noticed concrete follow-on work worth filing — a separate bug, a needed refactor, a missing test, a docs gap — that is OUT OF SCOPE for this PR, you may surface it for the human. This is OPTIONAL: only include genuine, actionable proposals, never invent work to fill it, and never list the change you just made.\n\n",
    );
    out.push_str(
        "If (and only if) you have followups, call `\"$BOSS_BIN\" propose followup-task` once per follow-up, during the run:\n\n\
         ```\n\
         \"$BOSS_BIN\" propose followup-task --name \"<short task title>\" --description \"<one paragraph of scope>\" --rationale \"<why it is worth doing>\"\n\
         ```\n\n",
    );
    out.push_str("- `--name` (required): a short task title.\n");
    out.push_str("- `--description` / `--description-file` (required, exactly one): one paragraph of scope. Prefer `--description-file` for anything with backticks, quotes, or multiple lines.\n");
    out.push_str("- `--rationale` (required): why it is worth doing.\n");
    out.push_str("- `--effort` (optional): one of `trivial` | `small` | `medium` | `large` | `max`.\n");
    out.push_str("- `--work-kind` (optional): one of `task` | `chore` | `project` (defaults to `chore`).\n\n");
    out.push_str("Example:\n\n```\n\"$BOSS_BIN\" propose followup-task --name \"Add retry/backoff to the X client\" --description \"The X client fails hard on transient 5xx; add bounded retry with jitter.\" --effort small --work-kind task --rationale \"Observed flakes during this task.\"\n```\n\n");
    out.push_str(
        "Do NOT call this at all if you have no followups — never calling it means \"no followups\", which is the normal case. Calling it does not block this PR — it upserts into the originating task's followup group for the human to review; task creation still requires the human's own batch-accept gesture.\n\n",
    );
    out.push_str(&format!(
        "As a fallback only (e.g. if `\"$BOSS_BIN\" propose` is unreachable), you may instead **write** a JSON array to this exact file (also exported as `$BOSS_STRUCTURED_OUTPUT`): `{output_path}`. Each array element is an object with `proposed_name` (required), `proposed_description` (required), `proposed_effort` (optional), `proposed_work_kind` (optional), and `rationale` (optional) — or append a `FOLLOWUPS:` sentinel plus fenced ```json array to your final message. Prefer `\"$BOSS_BIN\" propose followup-task` — it validates synchronously and is visible to the human immediately, instead of waiting until this run completes.\n\n",
    ));
    out.push_str(
        "**Phrasing matters:** a `followup-task` proposal is submitted, not filed — task creation still needs a human's batch-accept gesture. If your PR body or summary references one, say \"proposed follow-up `prp_…`\" (the id the command prints on success), never \"filed as a followup\" or \"tracked separately\" — you have no ability to file or track anything directly, and that phrasing would be false.\n",
    );
    out
}

/// Directive block for `kind = 'investigation'` tasks. States the
/// deliverable shape (one markdown doc, PR only, no code) and the
/// repo routing rules so the worker doesn't need to infer them.
///
/// Key divergence from design tasks:
/// - Destination repo is the product's `docs_repo` (or
///   `BOSS_USER_DOCS_REPO`) — NOT the product's code repo.
/// - No section template: free-form markdown. The investigation brief
///   drives the structure.
/// - PR is mandatory even on the user's personal docs repo. The
///   direct-push shortcut in the user's CLAUDE.md does NOT apply here:
///   the PR review window is the user's opportunity to edit the doc
///   before it is saved for posterity. Always open a PR.
///
/// The kanban doc affordance is derived from the task's `pr_url`, which
/// the engine auto-detects when the worker opens the PR — exactly like a
/// design task. The worker does NOT register any doc pointer; opening the
/// PR is the whole job.
fn compose_investigation_directive() -> String {
    let mut out = String::new();
    out.push_str("Expected outcome for this run:\n");
    out.push_str("- the deliverable is a **markdown document**, not code. Do not edit source code, build files, or anything other than the investigation doc.\n");
    out.push_str("- the PR for this run contains **only the markdown doc** (one new file). If you find yourself touching `.rs`, `.ts`, `.swift`, build files, or anything else, stop — you are out of scope.\n");
    out.push_str("- choose a filename that reflects the topic (e.g. `docs/investigations/my-topic.md`). Use an `investigations/` subdirectory if one exists in the repo, or create it.\n");
    out.push_str(&design::doc_structure_conventions_block());
    out.push_str("- open a PR with the doc regardless of which repo it lands in. Do NOT push directly to `main` even on the user's personal docs repo (e.g. `brianduff/docs`). The PR is the user's edit window. The kanban card's doc link is derived from this PR automatically — there is no separate pointer to register.\n");
    out.push_str("- investigations do not touch code. If the description asks for both research and a code change, write only the investigation doc and note the follow-up code changes at the end of the doc for the user to file separately.\n");
    out
}

/// Directive block for `kind = 'revision'` tasks.
///
/// A revision's deliverable is a NEW COMMIT on an EXISTING pull request —
/// the PR owned by the parent task's chain root.  The revision worker must
/// NOT open a new PR.  The parent's PR URL is carried in
/// `execution.pr_url` (set at dispatch time).
///
/// When `conflict_attempt` or `ci_attempt` is `Some`, a signal-specific
/// diagnostic fragment is appended (design Q3 of
/// `unify-pr-remediation-on-revisions.md`): the existing diagnosis/log
/// rendering from the bespoke composers is lifted into the shared revision
/// directive rather than duplicated across three nearly-identical prompts.
fn compose_revision_directive(
    execution: &crate::work::WorkExecution,
    work_item: &WorkItem,
    workspace_path: &Path,
    conflict_attempt: Option<&ConflictResolution>,
    ci_attempt: Option<&CiRemediation>,
    merge_order_preservation: &[String],
    // (recovered_work, worker_signal_proposals_seam_enabled,
    //  deferred_scope_proposals_seam_enabled, run_done_proposals_seam_enabled,
    //  bazel_workspace)
    // — bundled to keep the parameter count under clippy::too_many_arguments.
    recovery_and_proposals: (bool, bool, bool, bool, Option<bool>, bool),
) -> String {
    let (
        recovered_work,
        worker_signal_proposals_seam_enabled,
        deferred_scope_proposals_seam_enabled,
        run_done_proposals_seam_enabled,
        bazel_workspace,
        remote_workspace,
    ) = recovery_and_proposals;
    let cube = boss_engine_worker_bin::WORKER_CUBE_INVOCATION;
    let parent_pr_url = execution.pr_url.as_deref().unwrap_or("(unknown)");
    let pr_number = boss_github::pr_url::pr_number_from_url(parent_pr_url)
        .map(|n| n.to_string())
        .unwrap_or_else(|| "?".into());
    let repo_slug = git_utils::repo_slug::parse_github_slug(&execution.repo_remote_url)
        .unwrap_or_else(|| "<owner/repo>".to_owned());
    // Bazel conflict-resolution revisions push as soon as the merged code
    // compiles (tests run in the PR's CI). Non-Bazel conflict revisions
    // must also run the repo's documented test commands. Other revisions
    // keep the full build-and-test-before-push gate.
    let is_conflict_resolution = conflict_attempt.is_some();
    let mut out = String::new();
    out.push_str("Expected outcome for this run:\n");
    out.push_str("- This is a **REVISION** task. Your deliverable is an update to an EXISTING pull request — typically a new commit on the PR branch, or a rebase if that is all that is needed. A revision never opens a new PR. The engine preserves unpublished workspace edits at teardown.\n");
    out.push_str(&format!("- The parent PR is #{pr_number} at {parent_pr_url}.\n"));
    out.push_str("- Implement the requested changes in the Task description at the end of this prompt.\n");
    if let WorkItem::Task(task) | WorkItem::Chore(task) = work_item
        && task
            .created_via
            .starts_with(boss_protocol::CREATED_VIA_GUIDE_COMMENT_PREFIX)
    {
        out.push_str(
            "\nThis revision was dispatched from review-guide feedback. \
             Editing generated Markdown cannot satisfy an implementation request. \
             An outdated quoted guide is context, not authority over the current code. \
             Inspect the actual current PR, change implementation and tests, validate with \
             the repository's normal workflow, and update that same PR. Do not open a new PR.\n\
             Record a grounded per-comment outcome for every submitted comment with \
             `boss comment guide-outcome --comment-id <id> --disposition source_changed|answered|no_change --body \"<response>\"`. \
             Use `--regenerate` only after a confirmed prose error; regeneration goes through \
             guide reconciliation and does not resolve the comment by itself.\n",
        );
    }
    out.push_str(&format!(
        "\n**`gh` requires `--repo` in this workspace:** This repo is `{repo_slug}`. \
         `gh` cannot auto-detect the repo in a jj workspace (there is no `.git` \
         directory at the root — only `.jj/`). Pass `--repo {repo_slug}` on every \
         `gh` command: `gh pr view`, `gh pr checks`, `gh pr diff`, `gh api`, etc.\n"
    ));
    // Issue #804: revision chores on PR #250 were the worst
    // offenders for pushing red code. Apply the pre-push build gate for
    // the detected build system. Bazel conflict-resolution revisions
    // get the merge-correctness variant (build before push; tests run in
    // the PR's CI after the push) so a correct resolution is never
    // stranded behind a slow/flaky full-suite run. Non-Bazel conflict
    // revisions require the repo's documented compile, type-check AND
    // test commands.
    out.push_str(&prepush_gate_text(
        bazel_workspace,
        (!remote_workspace).then_some(workspace_path),
        is_conflict_resolution,
        worker_signal_proposals_seam_enabled,
        run_done_proposals_seam_enabled,
    ));
    out.push('\n');
    out.push_str("## Workspace state\n");
    // `pr_number != "?"` is equivalent to `execution.pr_url` being a parseable
    // GitHub PR URL, which is exactly when the engine called `cube workspace goto`
    // to position the workspace at the PR head. Without a parseable URL,
    // the workspace is on main and the worker must position it manually.
    if recovered_work {
        out.push_str(
            "The engine recovered this revision's prior work from its recorded execution bookmark. The engine did NOT run `cube workspace goto` for this \
             run, and running it now — or `jj new main` — would discard the preserved commits. Stay at `@`: \
             inspect `jj status`, `jj diff`, and `jj log -r '::@' -n 10` to see what the prior worker left, \
             rebase the preserved work using the mandatory steps below, then continue with the requested changes.\n",
        );
    } else if pr_number != "?" {
        if is_conflict_resolution {
            out.push_str(&format!("The engine pre-positioned this workspace via `{cube} workspace goto`, so you are already on a fresh editable commit whose parent is the PR head — no branch discovery or checkout is needed. Do NOT start making changes yet: this is a conflict-resolution revision, and the ground-truth block below requires you to check GitHub's mergeable status and re-run the rebase FIRST.\n"));
        } else {
            out.push_str(&format!("The engine pre-positioned this workspace via `{cube} workspace goto`, so you are already on a fresh editable commit whose parent is the PR head. Rebase before making changes — no branch discovery or checkout is needed.\n"));
        }
        out.push('\n');
        out.push_str(
            "**Fallback** (only if the workspace is NOT already positioned on an editable change atop the PR head):\n",
        );
        out.push_str("```\n");
        out.push_str(&format!("{cube} workspace goto --pr {pr_number}\n"));
        out.push_str("```\n");
    } else {
        out.push_str(
            "**The engine could not determine the PR number from the pr_url field. \
             You MUST position the workspace manually before making any changes \
             (replace `<n>` with the actual PR number):**\n",
        );
        out.push_str("```\n");
        out.push_str(&format!("{cube} workspace goto --pr <n>\n"));
        out.push_str("```\n");
    }
    out.push_str("Do not use `gh pr checkout` or `git checkout`. Use `jj edit --ignore-immutable <full-commit-id>` only to resolve a conflicted rebased commit, preserving its description; keep a local bookmark on your working-copy tip and return via that bookmark afterward.\n");
    out.push('\n');
    out.push_str("Steps:\n");
    out.push_str(revision_rebase::REBASE_FIRST);
    out.push_str("1. After the mandatory rebase, make the requested change.\n");
    out.push_str("2. `jj describe -m \"<short message describing THIS revision's change>\"`\n");
    out.push_str("3. Find the parent bookmark name and advance it to the new commit:\n");
    out.push_str("   ```\n");
    out.push_str("   # Read the branch from the bound PR, including when recovered commits are ahead of it:\n");
    out.push_str(&format!(
        "   gh pr view {pr_number} -R {repo_slug} --json headRefName --jq .headRefName\n"
    ));
    out.push_str("   # Advance the local bookmark:\n");
    out.push_str("   jj bookmark set <parent-branch-name> -r @\n");
    out.push_str("   ```\n");
    out.push_str(&format!(
        "4. `{cube} pr update --branch <parent-branch-name>`   # pushes to the existing PR; no GIT_DIR or push flags needed.\n",
    ));
    out.push_str("5. **Update the PR title AND description** — this is a required step, not optional:\n");
    out.push_str(&format!(
        "   a. Read the current title and description: `gh pr view {pr_number} -R {repo_slug} --json title,body -q '\"title: \" + .title + \"\\n\\n\" + .body'`\n"
    ));
    out.push_str("   b. Compare the title and description carefully against what the PR NOW does after your change. Pay special attention to any section that describes behaviour, scope, or approach that this revision REVERSES, supersedes, or obsoletes — those sections MUST be corrected or removed. A description that tells a reviewer the exact opposite of what the code does is worse than a terse one.\n");
    out.push_str(&format!("   b2. **PR title — check it explicitly.** If the revision changes or overturns the PR's scope or conclusion (e.g. the original PR claimed something was not a bug but this revision fixes the bug), the title MUST be updated to reflect the final state. A title that contradicts the committed code is a defect. Update it with: `gh pr edit {pr_number} --title \"<accurate new title>\" -R {repo_slug}`\n"));
    out.push_str("   c. If any part of the description is now inaccurate, write the corrected body to a temp file and apply it:\n");
    out.push_str(&format!(
        "      `body=$(mktemp) && <write corrected body to $body> && gh pr edit {pr_number} --body-file \"$body\" -R {repo_slug}`\n"
    ));
    out.push_str(
        "      Never pass the body as an inline `--body` argument — the shell evaluates backticks and `$(...)`.\n",
    );
    out.push_str("   d. What to write: rewrite the description so it is accurate and self-contained for reviewers NOW. The main summary must describe the CURRENT state — what the PR does, not what it used to do. Do NOT append a changelog that leaves a contradictory original summary above it; instead correct the summary in place. A short \"Changes in this revision\" note may follow the corrected summary if it adds context, but it must never contradict or overshadow the corrected summary.\n");
    out.push_str("   e. A revision may skip steps c–d ONLY if it changes ZERO source files (e.g. a PR-description-only fix or a pure markdown/comment edit) AND involves no rebase, merge, or conflict resolution. Rebase and conflict-resolution revisions do NOT qualify for this skip — they touch compiled output and must go through the full description review. The title check (step b2) is NEVER skippable — always verify it.\n");
    out.push_str("   f. If, after the comparison in step b, the description already matches the PR's current state, do NOT edit it just to have touched it — leave it as-is and say so explicitly in your final response (e.g. \"PR description verified accurate against this revision's diff; no edit needed\"). The bar is whether the description describes the PR's current state, not whether this revision left a visible mark on it.\n");
    out.push('\n');
    out.push_str("6. **If this revision addresses automated review findings, post a findings-status summary comment on the PR.** This is a DIFFERENT artifact from the PR description in step 5, for a different reader: the description tells reviewers what the PR now does; this comment tells them what happened to each finding from the review pass that spawned this revision.\n");
    out.push_str(
        "   a. This applies ONLY when this task's description (the `- details:` block under \"Task description\" at the end of this prompt) enumerates review findings — look for one or more `### [<severity>] \
         <title>` sections, the shape an automated review pass renders. If this revision is \
         responding to a plain instruction from the repo owner with no such findings, SKIP the comment \
         entirely: do not post an empty table, and state in your final response that the \
         findings-status comment was not applicable.\n",
    );
    out.push_str(
        "   b. Every finding from that review pass must appear as a row, including ones you \
         did NOT change — a table listing only what you fixed defeats the purpose; the reviewer \
         needs to see what was consciously left.\n",
    );
    out.push_str(
        "   c. Post a NEW comment — do not edit or delete a findings-status comment from an \
         earlier revision pass on this PR. Each pass gets its own comment, so the history of \
         prior passes stays visible:\n",
    );
    out.push_str("   ```\n");
    out.push_str("   body=$(mktemp)\n");
    out.push_str("   cat > \"$body\" << 'EOF'\n");
    out.push_str("   ## Review findings — this revision\n");
    out.push_str("   \n");
    out.push_str("   | | Finding | Notes |\n");
    out.push_str("   |---|---|---|\n");
    out.push_str("   | ✅ | <finding title or file:line> | <one sentence: what changed> |\n");
    out.push_str(
        "   | ❌ | <finding title or file:line> | <one sentence: why it was left, or where it went instead> |\n",
    );
    out.push_str("   EOF\n");
    out.push_str(&format!(
        "   gh pr comment {pr_number} -R {repo_slug} --body-file \"$body\"\n"
    ));
    out.push_str("   ```\n");
    out.push_str(
        "   d. Formatting: ✅ or ❌ per row. The \"Finding\" column is a short identifier only \
         — the finding's title, or `file:line` — never the full finding text. The \"Notes\" \
         column is exactly one sentence. A ❌ row's sentence must say WHY the finding was left \
         (or where the issue went instead) — \"not addressed\" alone is not acceptable.\n",
    );
    out.push_str(
        "   e. Never reference a finding by an internal row id in this comment — title or \
         `file:line` only, per this repo's editorial rules against internal id shapes in \
         worker-authored text.\n",
    );
    out.push_str(
        "   f. This comment does not substitute for the PR description update in step 5 — both \
         are required when findings are present.\n",
    );
    out.push('\n');
    out.push_str(&format!(
        "7. Confirm the new commit is on the PR: `gh pr view {pr_number} -R {repo_slug}`\n"
    ));
    out.push_str(revision_rebase::VERIFY_MERGEABLE);
    out.push_str(&format!("Final-response PR URL: {parent_pr_url}\n"));
    out.push('\n');
    out.push_str("Preserve revision history — each revision adds a new commit on the PR branch; never amend, squash, drop, or reword existing commits. Rebasing and resolving its conflicts may change existing commit ids and trees, but must retain every commit and its description.\n");
    out.push('\n');
    let rebase_gate_clause = match (bazel_workspace, is_conflict_resolution) {
        (Some(true), true) => {
            "Rebase-only exception (VCS only — not a build-gate skip): if the ONLY thing needed to satisfy this revision is a rebase (e.g. rebasing the branch onto updated main) and the rebase produces NO diff whatsoever (zero changed files), it is valid to have NO new commit. Do not manufacture an empty or cosmetic commit. In that case, push the rebased branch and explain in your response that the revision was satisfied by a rebase with no code change. IMPORTANT: this exception covers VCS mechanics only — whether to add a new commit. It does NOT exempt you from the merge-correctness build gate. Any rebase, merge, or conflict resolution MUST run the `bazel build` merge-correctness gate (compile the touched/upstream targets, regenerate invalidated lockfiles) before pushing, even when the rebase appeared clean — a rebase merges upstream changes in and the resulting code is new and must compile. The full `bazel test` suite is NOT a precondition for this push; it runs in the PR's CI after you push. You MUST however run `bazel test` on the test targets affected by the conflicted source files (see the conflict-resolution gate above).\n"
        }
        (Some(true), false) => {
            "Rebase-only exception (VCS only — not a build-gate skip): if the ONLY thing needed to satisfy this revision is a rebase (e.g. rebasing the branch onto updated main) and the rebase produces NO diff whatsoever (zero changed files), it is valid to have NO new commit. Do not manufacture an empty or cosmetic commit. In that case, push the rebased branch and explain in your response that the revision was satisfied by a rebase with no code change. IMPORTANT: this exception covers VCS mechanics only — whether to add a new commit. It does NOT exempt you from the pre-push build gate. Any revision that involves a rebase, merge, or conflict resolution MUST run the full `bazel build` + `bazel test` gate before pushing, even when the rebase appeared clean. A rebase merges upstream changes into your branch — the resulting code is new and must be compiled and tested. This is exactly where compile errors get reintroduced.\n"
        }
        (Some(false), _) => repo_gate::non_bazel_rebase_clause(is_conflict_resolution),
        (None, _) => repo_gate::unresolved_rebase_clause(is_conflict_resolution),
    };
    out.push_str(rebase_gate_clause);
    out.push_str("For a rebase-only result, leave an empty editable child uncommitted: if `jj diff -r @` is empty and `@` is the fresh child the engine created, advance the parent PR bookmark to `@-`, not `@`, and skip `jj describe`. Push that rebased head after validation. This does not authorize dropping any existing PR commit.\n");
    out.push('\n');
    out.push_str("Constraints:\n");
    out.push_str(&format!(
        "- A revision never opens a new PR. Do NOT run `gh pr create` or `{cube} pr create`. Push in-scope commits to the existing parent PR with `{cube} pr update --branch <parent-branch-name>`.\n"
    ));
    // Stored questions do not finalize the worker with the completion seam off.
    if run_done_proposals_seam_enabled {
        out.push_str(
        "- Work that must land in another PR before this revision can finish goes through `\"$BOSS_BIN\" propose done --outcome blocked --summary \"<blocker>\" --answer-type create-prerequisite-task --prerequisite-name \"<short task name>\" --prerequisite-brief \"<self-contained description>\" --explanation-file /tmp/explanation.txt` when that work has no existing owner, or `--answer-type link-prerequisite-task --prerequisite-pr \"<github-pr>\"` (and/or `--prerequisite-id`) when an existing open task already owns it; the revision waits for it and is redispatched once it is done. `\"$BOSS_BIN\" propose followup-task --name \"<short title>\" --description \"<one paragraph of scope>\" --rationale \"<why a separate PR>\"` is only for non-blocking work that can happen later. Finish the in-scope work on this parent PR. Do not declare you could not complete.\n",
    );
    } else {
        out.push_str("- If another PR must land first, report the dependency using the blocker channel taught below. Use followup-task only for non-blocking work that can happen later. Finish the in-scope work on the parent PR.\n");
    }
    if worker_signal_proposals_seam_enabled {
        out.push_str(
            "- If a guard, policy, or decision blocks progress, use `\"$BOSS_BIN\" propose blocked --reason \"<specific question>\"` instead of declaring you could not complete.\n",
        );
    } else {
        out.push_str(
            "- If a guard, policy, or decision blocks progress, emit a `[blocked] reason=\"<specific question>\"` marker instead of declaring you could not complete.\n",
        );
    }
    out.push_str("- Push to the existing parent branch.\n");
    out.push_str("- Before pushing, verify your changes are real with `jj diff -r @`. If the diff is empty and this is NOT a rebase-only revision, stop and explain.\n");
    out.push('\n');
    out.push_str(check_bypass_prohibition_text());
    out.push('\n');
    // Include the escalation section so every revision gate (Bazel, non-Bazel
    // or unresolved) has the blocker syntax, --level sibling verb, and
    // bootstrap-fallback guidance it references.
    out.push_str(&worker_escalation_protocol_directive(
        worker_signal_proposals_seam_enabled,
    ));
    out.push_str(&deferred_scope_directive(deferred_scope_proposals_seam_enabled));
    out.push_str(&revision_no_op_completion_directive(
        worker_signal_proposals_seam_enabled,
    ));
    out.push_str("The revision's post-push steps remain your responsibility: finish them before your final response; a push or staged PR URL alone does not mean the revision is done. The driver-resolved boundary after that response is the completion handshake.\n");
    if let Some(attempt) = conflict_attempt {
        out.push_str(&compose_conflict_resolution_fragment(attempt, bazel_workspace));
        out.push_str(&compose_merge_order_preservation_fragment(merge_order_preservation));
    }
    if let Some(attempt) = ci_attempt {
        out.push_str(&compose_ci_remediation_fragment(attempt, bazel_workspace));
    }
    out
}

/// Render one human-facing line per already-merged `merge_order` sibling,
/// naming the task and (when known) the PR whose surfaces the forward-port
/// must preserve.
pub(super) fn render_merge_order_preservation_lines(
    siblings: &[crate::work_dependencies::MergeOrderMergedSibling],
) -> Vec<String> {
    siblings
        .iter()
        .map(|s| match &s.pr_url {
            Some(url) if !url.is_empty() => format!("`{}` (merged: {url})", s.task_id),
            _ => format!("`{}`", s.task_id),
        })
        .collect()
}

/// Sibling-specific preservation clause for a forward-port conflict brief
/// (merge_order sequencing, direction 2). When the conflict revision's parent
/// has a `merge_order` sibling that already merged, the base moved *because*
/// that overlap partner landed — so this resolution is exactly the incident-002
/// forward-port hazard. Name the merged sibling(s) explicitly so the worker
/// knows precisely which merged work to preserve; the both-parents deletion
/// tripwire ([`crate::merge_parent_deletion`]) verifies the result regardless.
///
/// Empty `merged_siblings` ⇒ empty string (no overlap partner merged; the
/// generic preservation rule already present in the conflict fragment stands).
fn compose_merge_order_preservation_fragment(merged_siblings: &[String]) -> String {
    if merged_siblings.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    out.push_str("\n### Merge-order preservation contract (sibling overlap — CRITICAL)\n\n");
    out.push_str(
        "This PR was flagged at planning time as editing files that overlap with a sibling \
         task, and that sibling has now **merged first** — which is exactly why your base \
         moved. This is the incident-002 forward-port hazard: the conflict exists *because* \
         merged work landed on your base. You MUST integrate (never delete) the following \
         merged sibling's surfaces:\n\n",
    );
    for sib in merged_siblings {
        out.push_str(&format!("- {sib}\n"));
    }
    out.push_str(
        "\nDeleting any surface these siblings added — to make the conflict disappear — is a \
         defect, not a resolution. If you believe a surface is genuinely superseded, STOP and \
         escalate per the preservation rule above (cite the design doc; do not push a deletion). \
         The engine's both-parents deletion tripwire diffs your resolution against the merged \
         base and will halt auto-progression on any merged-parent surface you remove.\n\n",
    );
    out
}

fn compose_queue_ci_fragment(attempt: &CiRemediation, bazel_workspace: Option<bool>) -> String {
    let mut out = format!(
        "\n## Merge-queue CI verification\n\nFailure source: the failing merge-queue build, its jobs and logs below. The PR head's checks are not evidence.\n\nPR: {}\nBranch: `{}`\nAttempt: `{}`\nQueue commit: `{}`\n\n### Failing required checks\n\n",
        attempt.pr_url,
        attempt.head_branch,
        attempt.id,
        attempt
            .before_commit_sha
            .as_deref()
            .unwrap_or("resolve from the failing construction build"),
    );
    out.push_str(&render_failed_checks_markdown(&attempt.failed_checks).unwrap_or_else(||
        "No checks captured. Resolve the failing build from the queue commit's commit statuses and check-runs; never substitute `gh pr checks`. If the build cannot be obtained, verification remains unsatisfied and the run must remain visibly failed.\n".into()));
    if let Some(commands) = render_bk_log_commands(&attempt.failed_checks) {
        out.push_str(&commands);
    }
    if let Some(base) = &attempt.queue_base_sha {
        out.push_str(&format!(
            "\nQueue base commit (first parent of the failing construction): `{base}`\n"
        ));
    }
    if let Some(log) = &attempt.log_excerpt {
        out.push_str(&format!("\nQueue job log excerpt:\n```\n{log}\n```\n"));
    }
    let (step3, evidence_command, evidence_output) = match bazel_workspace {
        Some(true) => (
            "3. On that main-rebased tree, use `bazel test` for EVERY failed test target, and `bazel build` for every failed build target. A fast whole-job failure requires the job's FULL build/test invocation and target set from its script, not one isolated test. A job that does not use Bazel (e.g. an `npm ci && npm run build && npm run test` frontend job) is verified by running that job's own npm/pnpm/yarn invocation in full. Include all shards; do not use test filters, suppress tests, or bypass caches. Fix failures and repeat the affected verification. Record each command, output and real exit code. A passing rerun on the old PR branch does not count.",
            "bazel test //path:each_failed_target",
            "<Bazel result summary>",
        ),
        Some(false) => (
            "3. On that main-rebased tree, re-run each failing job's own documented invocation in full — the captured verification contract (`BOSS_CI_VERIFICATION.json`) when present, otherwise the job's own npm/pnpm/yarn invocation (for example `npm ci && npm run build && npm test`) or `checkleft run` for a lint job. The engine accepts only those commands as evidence; cargo, go, make, and other undocumented invocations are rejected. If a job has no declaration and is not an npm/pnpm/yarn or lint job, use the evidence-unavailable escalation below naming the rejected command. A fast whole-job failure requires that full invocation and its documented target set, not one isolated test. Include all shards; do not use test filters, suppress tests, or bypass caches. Fix failures and repeat the affected verification. Record each command, output and real exit code. A passing rerun on the old PR branch does not count.",
            "<the failing job's documented invocation, copied in full>",
            "<command result summary with the real exit code>",
        ),
        None => (
            "3. On that main-rebased tree, identify the build system on this execution host (`MODULE.bazel`, `WORKSPACE`, `WORKSPACE.bazel` at the workspace root). If Bazel markers are present, use `bazel test` for EVERY failed test target and `bazel build` for every failed build target (a fast whole-job failure requires the job's FULL build/test invocation). If they are not, re-run each failing job's captured verification contract (`BOSS_CI_VERIFICATION.json`) in full; for jobs without a declaration the engine accepts only the job's own npm/pnpm/yarn invocation or `checkleft run` for a lint job. If nothing discoverable matches those, use the evidence-unavailable escalation below. Include all shards; do not use test filters, suppress tests, or bypass caches. Fix failures and repeat the affected verification. Record each command, output and real exit code. A passing rerun on the old PR branch does not count.",
            "<the command the engine accepts for this job>",
            "<command result summary with the real exit code>",
        ),
    };
    out.push_str(crate::work::queue_ci_evidence::EVIDENCE_UNAVAILABLE);
    out.push_str(&format!(
        r#"
Before any verdict (including flaky, infra, unfixable or cannot complete):

1. Read the failing queue build's jobs and logs. Record its queue commit and queue base commit. Fetch the queue commit's parents with `gh api repos/<owner>/<repo>/commits/<queue-sha> --jq '.parents[].sha'` and use the build's checkout/merge metadata to identify the base (a batch can contain sibling PRs). This is the historical queue base, distinct from today's main. Fetch statuses at that queue SHA if the build was not captured: `gh api repos/<owner>/<repo>/commits/<queue-sha>/status`; also inspect `/check-runs`.
2. Run `"$CUBE_BIN" workspace local-rebase --pr <bound-pr-number>` to fetch the actual GitHub remote and rebase onto the PR's actual base branch. Resolve conflicts by integrating both sides. Record the full destination SHA and the final tested head SHA. Preserve published PR bookmarks after rebasing. Do this even if the base is already an ancestor: verify and record that fact.
{step3}
4. Run `checkleft run`. Push substantive changes or a changed rebase through `"$CUBE_BIN" pr update` to the existing PR. If the verified head is unchanged, do not make an empty or cosmetic commit: requeue that same head as described below.

Write a JSON evidence file, for example `/tmp/queue-ci-evidence.json`:
```json
{{
  "main_sha": "<full current origin/main SHA used for rebase>",
  "verified_head_sha": "<full final tested PR head SHA>",
  "queue_sha": "<full failing queue commit SHA>",
  "queue_base_sha": "<full base SHA of that failing queue build>",
  "runs": [{{
    "check_name": "<exact captured failing check name>",
    "source_url": "<captured target_url including job fragment, or resolved HTTPS build URL if absent>",
    "command": "{evidence_command}",
    "exit_code": 0,
    "output": "{evidence_output}",
    "coverage": "<all failed targets from this job, or its full invocation for a whole-job failure>"
  }}]
}}
```
For a failing lint job (the captured check name's last `/` segment is the Buildkite job label), record `checkleft run` and its output as that job's verification command. Include every failing check name and job URL and every required build/test invocation. Only successful verification of this tree permits a terminal declaration. The engine rejects missing, incomplete, wrong-queue or failing evidence every time; repeating the declaration does not waive the gate. Do not classify from green PR-head checks, hand resubmission back to someone else, or use branch-CI noop/retrigger shortcuts for this queue failure. `engine ci classify` requires `--queue-ci-evidence-file` for every class except `tractable`; `tractable` is metadata and can be recorded before verification.

If verification passed but a genuine external blocker prevents recovery, both `"$BOSS_BIN" engine ci mark-failed --attempt-id <attempt> --reason <reason> --queue-ci-evidence-file /tmp/queue-ci-evidence.json` and `"$BOSS_BIN" propose done --outcome blocked --summary <reason> --queue-ci-evidence-file /tmp/queue-ci-evidence.json` require that evidence. State the main SHA, targets and results in the summary too. An unsatisfied gate must stay loud; do not claim completion.
"#
    ));
    if attempt.failure_kind.as_deref() == Some("merge_queue_rebounce") {
        out.push_str(r#"
### Re-enqueue the verified GitHub head

If you pushed a changed head and its checks are still pending, arm normal queue entry with `gh pr merge <PR URL> --auto --squash --match-head-commit <verified_head_sha>` (use the repository's configured merge method). A successful request lets GitHub enqueue once checks pass; declare delivered with the verification evidence and stop without waiting for CI. An actual queue-entry receipt is required when delivering an unchanged head, whose already-green checks cannot establish any progress by themselves.

GitHub's `enqueuePullRequest` mutation accepts the existing head SHA; a new SHA is not required. Read the PR node ID with `gh pr view <PR URL> --json id,headRefOid`, check that headRefOid equals verified_head_sha, and enqueue once using the tested SHA as the concurrency guard:
```sh
gh api graphql -f query='mutation($id: ID!, $head: GitObjectID!) { enqueuePullRequest(input: {pullRequestId: $id, expectedHeadOid: $head}) { mergeQueueEntry { id enqueuedAt } } }' -f id='<PR node ID>' -f head='<verified_head_sha>'
```
If already queued, read its existing entry ID with `gh api graphql -f query='query($id: ID!) { node(id: $id) { ... on PullRequest { headRefOid mergeQueueEntry { id enqueuedAt } } } }' -f id='<PR node ID>'`. Put the returned entry ID in `queue_entry_id` and its `enqueuedAt` in `queue_entry_enqueued_at` in the evidence file; the engine checks the receipt against GitHub after you declare and flags a mismatch. A rejected mutation is not a receipt: resolve its error, do not loop enqueue until green. This requests a normal queue build with all checks still required. Do not poll CI to completion.
"#);
    } else {
        out.push_str("\n### Re-enter the Trunk queue\n\nDeclare the verified revision delivered. The engine's existing poller resubmits once the revision is in review and head CI is green; it does not require a changed head SHA. Do not submit a competing queue request.\n");
    }
    out.push_str("\nFinish with `\"$BOSS_BIN\" propose done --outcome delivered --summary <main-SHA-and-target-results> --queue-ci-evidence-file /tmp/queue-ci-evidence.json`. Verified requeue is a delivery even when no code changed. This queue-specific completion path replaces any generic requirement to produce a diff or new head SHA.\n");
    out
}

/// The "porting is normal conflict work" guidance and the stop conditions for a
/// conflict-resolution revision.
///
/// The bar for stopping on `architectural_mismatch` is very high: refactor
/// cases (files moved or deleted, modules or crates split or renamed, helpers
/// behind a new crate boundary, migrations that must move, every commit
/// conflicting) are named here as ordinary conflict work. Once the repo owner
/// has answered the architectural-mismatch question for this attempt, that
/// exit is not offered at all and the engine refuses it.
fn conflict_porting_and_stop_conditions(attempt: &ConflictResolution) -> String {
    let mut out = String::new();
    out.push_str("\n### Porting is part of conflict resolution\n\n");
    out.push_str(
        "`main` may have been refactored under this PR. All of the following are **normal conflict \
         work, never grounds to stop**:\n\n\
         - files moved or deleted on `main`;\n\
         - modules or crates split or renamed;\n\
         - helpers that became private or moved behind a new crate boundary;\n\
         - migrations that must move to another crate's sequence;\n\
         - every commit of the PR conflicting.\n\n\
         Study `main`'s new layout first: find where the code this PR changes lives now (read the \
         log of `main` since the base, search for the moved symbols, and read the PRs that moved \
         them), then port the change's **intent** onto that layout, commit by commit, putting code \
         where it now lives. Preserve the PR's behaviour and every earlier review fix. A resolution \
         that only makes the textual conflict disappear is not enough.\n\n\
         **Effort is not a reason to stop.** If the port is bigger than this attempt's sizing, keep \
         going and emit the effort-escalation marker described above. Never exit because the work \
         is large.\n\n",
    );
    out.push_str("### Stop conditions\n\n");
    out.push_str(
        "If one of the following applies, comment on the PR explaining the situation,\n\
         do NOT push, and run `\"$BOSS_BIN\" engine conflicts mark-failed <attempt-id> --reason <r>`\n\
         with the appropriate reason — the engine will mark the attempt `failed`:\n\n\
            1. **Semantic obsolescence** — the upstream change accomplished what this PR\n   \
            was trying to do. Reason: `obsolescence_suspected`.\n\
            2. **Product decision required** — the conflict needs a human choice between\n   \
            two valid resolutions. Reason: `product_decision_required`.\n\n",
    );
    if attempt.mismatch_exit_barred {
        out.push_str(
            "`architectural_mismatch` is **not** an allowed exit for this attempt: the repo owner has \
             already decided how to proceed, and the engine refuses that reason. Resolve the conflicts \
             against the refactored code and push.\n\n",
        );
    } else {
        out.push_str(
            "### Architectural mismatch\n\n\
             A *behavioural* conflict that remains after a genuine \
             attempt to port the change onto `main`'s new layout. The reference case: this PR adds a \
             feature to a subsystem that `main` deleted completely, so the feature has nowhere to \
             live. Comparable: `main` redesigned the concept the PR changes so there is no faithful \
             place for its behaviour, or `main`'s new behaviour directly contradicts the PR's intent \
             and needs a product decision. A subsystem that was moved, split or renamed — rather than \
             deleted — never meets this bar. \"Too many conflicts\", \"files moved\" and \"large \
             rewrite\" are rejected. You must have studied `main`'s new layout and attempted the port \
             first, and the command requires the evidence:\n\n\
             ```\n\
             \"$BOSS_BIN\" engine conflicts mark-failed <attempt-id> --reason architectural_mismatch \\\n  \
             --basis <subsystem_deleted|concept_redesigned|behaviour_contradiction> \\\n  \
             --conflicting-commits \"<the commits that conflict>\" \\\n  \
             --main-changes \"<files or symbols that moved or were deleted on main, and the PRs that did it>\" \\\n  \
             --attempted-port \"<what you tried when porting>\" \\\n  \
             --contradiction \"<the specific behavioural contradiction, in one sentence>\" \\\n  \
             --recommendation \"<one line: rewrite onto the new base, or force a merge>\"\n\
             ```\n\n\
             This does not fail the attempt. Do not push, then declare \
             `propose done --outcome blocked`: the engine asks the repo owner to choose between \
             rewriting onto the new base and forcing a merge.\n\n",
        );
    }
    out.push_str("Do NOT close the PR yourself. Closing is the human's call.\n\n");
    out
}

/// Signal-specific fragment appended to `compose_revision_directive` when the
/// revision was created with `created_via = "merge-conflict:<crz_id>"`.
///
/// Provides the conflict context and diagnosis that the worker needs to
/// resolve the merge conflict — identical in content to the bespoke
/// `compose_conflict_resolution_prompt` except that the branch/push spine
/// is already covered by the shared revision directive, so this fragment
/// covers only the signal-specific parts: the diagnosis block, rebase
/// instructions, stop conditions, and post-resolution PR comment template.
fn compose_conflict_resolution_fragment(attempt: &ConflictResolution, bazel_workspace: Option<bool>) -> String {
    let cube = boss_engine_worker_bin::WORKER_CUBE_INVOCATION;
    let mut out = String::new();
    out.push_str("\n---\n\n");
    out.push_str(&format!(
        "## Conflict resolution context: PR #{pr_num} against `{base}`\n\n",
        pr_num = attempt.pr_number,
        base = attempt.base_branch,
    ));
    out.push_str(&format!(
        "**Branch**: `{}` based off `{}`\n",
        attempt.head_branch, attempt.base_branch,
    ));
    if let Some(base_sha) = attempt.base_sha_at_trigger.as_deref() {
        out.push_str(&format!(
            "**Base sha at conflict detection**: `{base_sha}` (current `{}` may be ahead)\n",
            attempt.base_branch,
        ));
    }
    out.push_str(&format!("**Attempt id**: `{}`\n\n", attempt.id));
    out.push_str(
        "This PR was in code review when `main` moved under it. The PR's diff against\n\
         the current `main` does not apply cleanly. Your task in step 3 above is to\n\
         resolve the conflicts — **you are not adding new work to this PR.**\n\n",
    );
    out.push_str(&compose_conflict_ground_truth_fragment(attempt));
    let lockfile_tools = match bazel_workspace {
        Some(true) => {
            "For `MODULE.bazel.lock`, run `bazel mod deps --lockfile_mode=update`; for `Cargo.lock`, \
             use Cargo's lockfile generator through the repository's supported tooling."
        }
        Some(false) => {
            "Use the package manager that owns the lockfile, as the repository documents it: for \
             `package-lock.json`, run `npm install` (or `npm install --package-lock-only`); for \
             `yarn.lock` or `pnpm-lock.yaml`, run `yarn install` or `pnpm install`; for `Cargo.lock`, \
             use Cargo's lockfile generator through the repository's supported tooling."
        }
        None => {
            "If the workspace has Bazel markers, run `bazel mod deps --lockfile_mode=update` for \
             `MODULE.bazel.lock` and use Cargo's lockfile generator through the repository's \
             supported tooling for `Cargo.lock`. Otherwise use the package manager that owns the \
             lockfile, as the repository documents it: for `package-lock.json`, run `npm install` \
             (or `npm install --package-lock-only`); for `yarn.lock` or `pnpm-lock.yaml`, run \
             `yarn install` or `pnpm install`; for `Cargo.lock`, use Cargo's lockfile generator \
             through the repository's supported tooling."
        }
    };
    out.push_str(&format!(
        "### Generated lockfiles\n\n\
         Never hand-merge generated lockfiles or ask a model to choose their entries. \
         First reconcile the source manifests, then restore only the lockfile from the PR's \
         base branch and regenerate it with its owning tool against those merged inputs. \
         {lockfile_tools} Apply the same \
         base-and-regenerate rule to other package-manager lockfiles. A tool failure is a tooling \
         blocker, never permission to hand-edit the generated result. Verify GitHub reports the \
         bound PR `MERGEABLE` after pushing; a local clean tree or a moved head is insufficient.\n\n"
    ));
    out.push_str(
        "### Preservation rule (HARD CONSTRAINT — read before resolving)\n\n\
         A merge/forward-port resolution is a **reconciliation**, not an authoring surface. \
         Its only correct default is **preserve both sides**:\n\n\
         - **A resolution must NOT remove functionality introduced by either parent.** If \
         both `main` and this PR added a feature that now overlaps, integrate them — do not \
         drop one side to make the conflict disappear. Deleting the harder-to-merge side is \
         never the default resolution.\n\
         - **If you believe one side is genuinely superseded, STOP.** Do not delete it and \
         rationalize the removal. Deletion of code a merged parent added is a decision \
         for the repo owner, not a resolution choice: run `\"$BOSS_BIN\" engine conflicts mark-failed <attempt-id> \
         --reason product_decision_required`, comment on the PR explaining the situation, and \
         do NOT push a resolution that drops the feature.\n\
         - **Any removal of code a merged parent added must be called out explicitly** in your \
         PR comment and PR description (see the Removed section in the comment template below) \
         AND justified with a **specific design-doc citation** (path + section) that authorizes \
         the removal. \"It looks superseded\", \"it's now orphaned/dead\", or a clean `tsc`/build \
         is NOT a justification — a component is only \"orphaned\" if something other than this \
         very resolution orphaned it. Absent a design-doc citation that says one surface \
         replaces the other, both surfaces must survive.\n\n",
    );
    out.push_str(&format!(
        "### How to resolve jj conflicts (first-class conflicts — stacked branches)\n\n\
         **jj records conflicts IN each commit independently.** `jj git push` refuses to push \
         ANY commit that still contains a conflict, including ancestors. Resolving only the \
         working-copy tip does NOT clear conflicts baked into parent commits — this is the most \
         common failure mode on stacked branches.\n\n\
         **Step A — List every conflicted commit on the branch:**\n\
         Keep a local bookmark on the rebased `@` tip before editing any ancestor. Use the exact \
         `destination` from `workspace local-rebase --json` and that tip bookmark in every log below; \
         the published PR bookmark still points to the published head.\n\
         ```\n\
         jj log -r '<destination>..<rebased-tip-bookmark>' -T 'commit_id ++ \" \" ++ description.first_line() ++ \" conflicts=\" ++ conflict ++ \"\\n\"'\n\
         ```\n\
         Note every commit with `conflicts=true`.\n\n\
         **Step B — Resolve from the BASE upward:**\n\
         ```\n\
         jj edit --ignore-immutable <lowest-conflicted-full-commit-id>\n\
         ```\n\
         Fix the conflicted files in that commit (see structural-edit instructions below) so it \
         is conflict-free; descendants auto-rebase. Re-run the log from Step A and resolve the \
         next-lowest still-conflicted commit. Repeat until **no commit** in `<destination>..<rebased-tip-bookmark>` has \
         `conflicts=true`.\n\n\
         **Step C — Verify before pushing:**\n\
         ```\n\
         jj log -r '<destination>..<rebased-tip-bookmark>' -T 'conflict ++ \"\\n\"'\n\
         ```\n\
         Output must contain no `true`. Return to the tip bookmark, advance the publication branch, \
         and run the full build and test gate before `{cube} pr update --branch <branch>`.\n\n\
         **Do NOT** squash or resolve only at the working-copy tip — it cannot clear an \
         ancestor's conflict.\n\n\
         **Non-interactive env:** ALWAYS pass `-m \"…\"` to `jj describe`, `jj squash`, \
         `jj commit`, and `jj new`. The worker environment has no usable editor \
         (`EDITOR=false`); any jj command that opens an editor hard-fails with \
         \"Editor 'false' exited\". Never rely on the interactive editor.\n\n\
         **Structural edit — NOT line-range surgery:**\n\n\
         jj materializes each conflict as annotated regions directly in the file. \
         Resolve by **editing those regions in place**:\n\n\
         - Open the conflicted file and find the `<<<<<<<` / `>>>>>>>` marker blocks.\n\
         - Each block contains the conflict base and the two sides. Older jj labels them \
         `Contents of side #1` and `Contents of side #2`; newer jj labels each side with the \
         commit it comes from. Decide which content to keep (or merge both), then replace \
         the entire marker block with the resolved content.\n\
         - Alternatively, run `jj resolve <file>` to open a 3-way merge tool (e.g. vimdiff) \
         that handles the structured regions for you.\n\n\
         **Anti-pattern — do NOT do this:** grep for conflict markers, extract specific line \
         ranges, and concatenate them to rebuild the file. That approach silently drops hunks \
         (off-by-one, missed sections) and makes the resolution look like a from-scratch \
         rewrite. Edit the marker regions directly instead.\n\n",
    ));
    out.push_str("### Conflict diagnosis (from the engine's pre-spawn pass)\n\n");
    match attempt
        .conflict_diagnosis
        .as_deref()
        .map(serde_json::from_str::<ConflictDiagnosis>)
    {
        Some(Ok(diagnosis)) => out.push_str(&render_diagnosis_markdown(&diagnosis)),
        Some(Err(err)) => {
            out.push_str(&format!(
                "_Engine could not re-parse the diagnosis JSON (error: {err}). The\n\
                 raw blob is on `conflict_resolutions.conflict_diagnosis` if you need it._\n",
            ));
        }
        None => {
            out.push_str(
                "_No engine-collected diagnosis is available for this attempt. Use\n\
                 `jj st` and `jj resolve --list` after the rebase to discover the\n\
                 conflicts directly._\n",
            );
        }
    }
    out.push_str(&conflict_porting_and_stop_conditions(attempt));
    out.push('\n');
    out.push_str("### Post-resolution PR comment\n\n");
    out.push_str(
        "After you push the resolution, post a PR comment. Build it from the template below, \
         but two sections are **computed from your actual resolution diff** — do not paste the \
         placeholders verbatim:\n\n",
    );
    out.push_str(
        "1. **⚠️ Removed section (required, removal-forward).** Compute the set of files and \
         exported surfaces this resolution DELETES relative to the pre-resolution PR head and \
         to `main`. Run `jj diff -r @ --summary` (and, if useful, `gh pr diff <n> --repo \
         <owner/repo>`) and list, prominently and near the top:\n   \
         - every file the resolution removes (status `D`), and\n   \
         - every exported symbol / public surface (function, component, type, route, flag) it \
         removes that a merged parent added.\n   \
         If the resolution removes NOTHING, write `Removed: none` explicitly — do not omit the \
         section. A removal that is not listed here is a defect. For each removal, add the \
         design-doc citation that authorizes it (per the preservation rule above); if you \
         cannot cite one, you should not be removing it — STOP and escalate instead of \
         commenting.\n\n",
    );
    out.push_str(
        "2. **Prior-approvals line (conditional — do NOT fabricate a review history).** Only \
         claim approvals were dismissed if a prior review actually existed. Check it \
         deterministically:\n   \
         ```\n   \
         gh api repos/<owner/repo>/pulls/<n>/reviews --jq 'length'\n   \
         ```\n   \
         - If the count is `> 0`: include the line \"Branch force-pushed; per branch \
         protection, prior approvals have been dismissed.\"\n   \
         - If the count is `0`: OMIT that line entirely (there were no approvals to dismiss — \
         stating otherwise fabricates a vetting history).\n\n",
    );
    out.push_str("Template:\n\n");
    out.push_str(
        "```\n\
         🤖 boss resolved merge conflicts on this PR after `main` moved.\n\n\
         Resolutions:\n\
         - <per-file resolution summary>\n\n\
         ⚠️ Removed (computed from the resolution diff):\n\
         - <removed file / exported surface + design-doc citation authorizing it, or `none`>\n\n\
         <conditional: only if `gh api .../pulls/<n>/reviews` length > 0>\n\
         Branch force-pushed; per branch protection, prior approvals have been dismissed.\n\
         Re-review when ready.\n\
         ```\n\n",
    );
    out
}

/// The two commands a conflict-resolution worker must run, in order,
/// before it is allowed to form any opinion about whether the conflict
/// still exists — plus the `jj` divergence hazard that makes local
/// reasoning unsound in a shared cube object store.
///
/// Exists because a worker gave up 26 seconds into its run, asserting
/// "this conflict was already resolved and pushed in a prior attempt",
/// having run neither of these commands (incident 2026-07-23,
/// spinyfin/mono#2070). GitHub reported `mergeable: CONFLICTING` /
/// `mergeStateStatus: DIRTY` the whole time. Divergent `jj` change ids
/// made two diagnostic revsets resolve to two *different* commits — one
/// conflict-free but stacked on stale `main`, one on current `main` but
/// conflicted — and the worker ANDed the two answers into a conclusion no
/// single commit supported. `jj` flagged the hazard with a `??` suffix
/// from its first line of output; nothing in the prompt this function
/// composes told the worker what that meant.
///
/// The engine enforces this independently at the Stop boundary
/// ([`crate::conflict_stop_gate`]) — this fragment is the cooperative
/// half, not the guarantee.
fn compose_conflict_ground_truth_fragment(attempt: &ConflictResolution) -> String {
    let cube = boss_engine_worker_bin::WORKER_CUBE_INVOCATION;
    format!(
        "### Ground truth: run these FIRST, in this order (HARD GATE)\n\n\
         After inspecting the preserved work, before forming any opinion about whether this \
         conflict still exists:\n\n\
         **1. Ask GitHub — it is the only authority on whether this PR conflicts:**\n\n\
         ```\n\
         gh pr view {pr_url} --json mergeable,mergeStateStatus,headRefOid\n\
         ```\n\n\
         `mergeable: CONFLICTING` means the conflict is real and unresolved, no matter what \
         your local `jj` state suggests. `mergeable: UNKNOWN` means GitHub is still \
         recomputing — it is **not** a clean bill of health; re-run the query after the \
         rebase below. Only `mergeable: MERGEABLE` supports a claim that the conflict is \
         already resolved.\n\n\
         **2. Rebase — this is step 3 of these instructions and it is not optional:**\n\n\
         ```\n\
         {cube} workspace local-rebase --pr {pr_number}\n\
         ```\n\n\
         Inspect every rebased commit for conflicts and quote the rebase result in your final response. Do not push until the build gate passes.\n\n\
         **3. You may NOT conclude \"already resolved\" from local `jj` state alone.** \
         `conflicts=false` on some revset, \"the branch is a descendant of `main@origin`\", \
         and `jj git fetch` reporting \"Nothing changed\" are **not** evidence the conflict \
         is gone — a branch can satisfy all three while GitHub still reports `CONFLICTING`. \
         If you believe there is nothing to do, you must show the `gh pr view` output saying \
         `MERGEABLE` and a conflict-free rebased branch. Without \
         both, keep working.\n\n\
         **4. Divergent change ids make local revsets lie.** Cube workspaces share one `jj` \
         object store, so the same change id can name several commits. If any `jj` output \
         marks a change id as divergent (a `??` suffix such as `qtltpmoy??` before jj 0.37; \
         a `/0` or `/1` suffix such as `qtltpmoy/1` and the label `(divergent)` from 0.37), \
         or `jj bookmark list` reports the \
         branch \"ahead by N commits, behind by M commits\" against `@git`, that change is \
         **DIVERGENT**: change-id revsets resolve to an arbitrary copy, so every \
         `conflicts=` and `descendants()` answer you get is unsound, and two revsets in the \
         same session can silently answer about two different commits. Re-run every check \
         using **full commit ids**, never change ids; `jj edit <change-id>` will also \
         hard-fail with \"resolved to more than one revision\" (\"is divergent\" on newer jj). \
         Do not `jj abandon` a commit \
         you did not create in this run — every `mono-agent-*` workspace shares one `jj` \
         object store, so a duplicate you did not make may be another worker's live \
         in-progress commit.\n\n\
         **5. A non-zero exit from any `jj` or `gh` command in this section invalidates \
         whatever conclusion you were gathering.** Do not fall back to reasoning from stale \
         output, a partial result, or local state alone — re-run the command (after fixing \
         the underlying cause, if the failure is not transient) and only draw a conclusion \
         from a command that actually exited 0.\n\n",
        pr_url = attempt.pr_url,
        pr_number = attempt.pr_number,
    )
}

/// Signal-specific fragment appended to `compose_revision_directive` when the
/// revision was created with `created_via = "ci-fix:<crm_id>"`.
///
/// Provides the CI remediation context (failing checks, log excerpt, playbook)
/// that the worker needs to fix the failing CI — identical in content to the
/// bespoke `compose_ci_remediation_prompt` except that the branch/push spine
/// is already covered by the shared revision directive.
fn compose_ci_remediation_fragment(attempt: &CiRemediation, bazel_workspace: Option<bool>) -> String {
    if crate::work::queue_ci_evidence::queue_ci_verification_required(attempt) {
        return compose_queue_ci_fragment(attempt, bazel_workspace);
    }
    let is_trunk_eviction = attempt.failure_kind.as_deref() == Some("trunk_queue_eviction");
    let mut out = String::new();
    out.push_str("\n---\n\n");

    if is_trunk_eviction {
        out.push_str(&format!(
            "## CI remediation context: PR #{pr_num} ({kind}) — Trunk merge-queue eviction\n\n",
            pr_num = attempt.pr_number,
            kind = attempt.attempt_kind,
        ));
        out.push_str(
            "> This PR was evicted from the Trunk merge queue without captured failing checks. Its head checks are green and do not explain the eviction. Investigate the queue rejection using the STOP section below; do not invent a failing build or force a new commit.\n\n",
        );
    } else {
        out.push_str(&format!(
            "## CI remediation context: PR #{pr_num} ({kind}) — required checks failing\n\n",
            pr_num = attempt.pr_number,
            kind = attempt.attempt_kind,
        ));
    }

    if !attempt.head_branch.is_empty() {
        out.push_str(&format!("**Branch**: `{}`\n", attempt.head_branch));
    }
    out.push_str(&format!(
        "**Head sha at trigger**: `{}`\n",
        crate::work::merge_queue_rebounce_pr_head(&attempt.head_sha_at_trigger),
    ));
    out.push_str(&format!("**Attempt id**: `{}`\n\n", attempt.id));

    out.push_str("### Failing required checks\n\n");
    let captured_checks = render_failed_checks_markdown(&attempt.failed_checks);
    // A Trunk eviction with nothing captured is the shape that destroyed
    // flunge#1137: the engine could not name a failing build, the prompt
    // asserted one existed anyway, and the bail-out below was gated off.
    // Those attempts are now minted (a confirmed queue rejection is
    // authoritative even with no construction build); this STOP section
    // is what keeps the worker from inventing a fix. Merge-queue rebounce
    // *may* land with empty checks when evidence enrichment misses; that
    // path returns early into the queue CI fragment, never the Trunk bail-out.
    let trunk_eviction_without_evidence = is_trunk_eviction && captured_checks.is_none();
    match captured_checks {
        Some(md) => out.push_str(&md),
        None => {
            if is_trunk_eviction {
                out.push_str(&format!(
                    "_The engine did not capture the failing checks for this Trunk queue eviction. \
                     Do NOT use `gh pr checks` — it shows the PR-head checks, which are green. \
                     Instead, discover the failing build directly on Buildkite (org-wide, since more \
                     than one pipeline may build the episode branch): \
                     `bk api \"/builds?branch=trunk-merge/pr-{pr_num}/<episode-uuid>\"` if the episode \
                     uuid is known, otherwise `bk api \"/builds?state[]=failed&state[]=failing&per_page=100\"` \
                     filtered client-side to a branch starting with `trunk-merge/pr-{pr_num}/` (do NOT \
                     match `trunk-temp/*` — that is a different, non-gating branch). **A single page — \
                     especially an empty or truncated one — is not proof no such build exists.** Page \
                     with `&page=N` until a page comes back with fewer than `per_page` results, or state \
                     explicitly how many pages you searched, before concluding there is none._\n",
                    pr_num = attempt.pr_number,
                ));
            } else {
                out.push_str(
                    "_The engine did not record a parseable `failed_checks` blob for this attempt. \
                     Read `gh pr checks` to enumerate the failing required checks before deciding the fix._\n",
                );
            }
        }
    }
    out.push('\n');

    if let Some(bk_cmds) = render_bk_log_commands(&attempt.failed_checks) {
        out.push_str(&bk_cmds);
    }

    // The bail-out for "the engine cannot name a failing build". It is NOT
    // `mark-noop`: `handle_mark_ci_remediation_noop` rejects every queue-side
    // attempt outright, before it probes, because head-branch CI is green by
    // construction for these and so cannot validate the claim. Pointing a
    // worker at a verb the engine is guaranteed to refuse would be worse than
    // saying nothing. `mark-failed` is the terminal the engine does accept —
    // it is what the rejection message itself recommends.
    if trunk_eviction_without_evidence {
        let verify_failed_targets = match bazel_workspace {
            Some(true) => "run every failed target with Bazel (the full job invocation for whole-job failures)",
            Some(false) => {
                "run every failed target with that job's own documented invocation in full: the captured BOSS_CI_VERIFICATION.json contract when present, otherwise the job's own npm/pnpm/yarn invocation or `checkleft run` for a lint job; other undeclared commands (cargo, go, make) are not accepted as evidence"
            }
            None => {
                "identify the job's build system on this execution host and re-run the command the engine accepts as evidence (a Bazel build/test of the job's targets if Bazel markers are present; otherwise the job's own npm/pnpm/yarn invocation, `checkleft run` for a lint job, or the exact command in BOSS_CI_VERIFICATION.json)"
            }
        };
        out.push_str(crate::work::queue_ci_evidence::EVIDENCE_UNAVAILABLE);
        out.push_str("### If there is no failing build to find (STOP — do not invent one)\n\n");
        out.push_str(&format!(
            "The engine could not identify a failing build for this eviction, and its own \
             classification could not confirm the cause either. Trunk reports the same `failed` state \
             whether a construction build went red, the PR genuinely conflicts with the target branch, \
             or it merely collided with a sibling PR in the same batch — so it is entirely possible \
             **nothing is broken on this PR**, but the engine does not know that, and neither do you \
             yet. Determine the cause yourself, in this order, before deciding what (if anything) to \
             do:\n\n\
             1. **Trunk's newest bot comment** — `gh api repos/<owner>/<repo>/issues/{pr_num}/comments` \
             (paginate if needed) and read the newest `trunk-io[bot]` entry. Its prose names the cause \
             directly: \"...because there was a merge conflict\" is a real conflict against the target \
             branch; \"...because it conflicted with #N\" is a sibling-in-queue collision, not a defect \
             on this PR.\n\
             2. **GitHub's live mergeability** — `gh pr view {pr_num} --json mergeable,mergeStateStatus`, \
             read fresh, not from memory or an earlier command's output. `CONFLICTING` confirms a real \
             conflict. `UNKNOWN` means GitHub is still recomputing — re-run rather than treat it as an \
             answer either way.\n\
             3. **`jj status`** after `jj workspace update-stale` — names conflicted files offline, if \
             your own workspace copy has any.\n\
             4. **The Buildkite search above** — exhaustive (every page, or an explicit \"searched N \
             pages\" claim), not a single possibly-truncated page.\n\n\
             If every one of these says the PR is clean — no conflict, no sibling-in-queue collision, \
             and no failing `trunk-merge/pr-{pr_num}/*` build after an exhaustive search — that is your \
             answer: Trunk never got as far as testing, or the eviction has already cleared. Record it \
             and stop. The engine accepts a give-up without evidence only with `--reason` one of \
             `no-failing-build-found`, `merge-conflict` or `sibling-collision`:\n\n\
             ```\n\
             \"$BOSS_BIN\" engine ci mark-failed --attempt-id {attempt} --reason no-failing-build-found\n\
             ```\n\n\
             **If the search DOES find a failing `trunk-merge/pr-{pr_num}/*` build**, this is a real \
             merge-queue CI failure: rebase onto the freshly fetched PR base, {verify_failed_targets}, and give up or deliver only \
             with `--queue-ci-evidence-file` (main_sha, verified_head_sha, queue_sha, queue_base_sha \
             and successful runs). Without that file the engine rejects the give-up.\n\n\
             **Do NOT** reset, force-push, or invent a CI fix unless one of the checks \
             above found something concrete on **this PR** for you to act on. A revision whose head \
             ends up with an empty diff has destroyed the PR's contents, not fixed them. If your work \
             would produce a zero-diff commit, stop and mark the attempt failed instead.\n\n",
            pr_num = attempt.pr_number,
            attempt = attempt.id,
            verify_failed_targets = verify_failed_targets,
        ));
    }

    if !is_trunk_eviction {
        out.push_str("### If CI is already green (nothing to fix)\n\n");
        out.push_str(&format!(
            "Before assuming there is work to do, check the **current** state of the PR's required \
             checks (`gh pr checks {pr}` / `gh pr view {pr}`). If they are **already passing** — the \
             failure cleared on its own (a flaky check settled, `main` moved, or a stale failure was \
             re-detected) — you do NOT have to invent a fix. Declare it; the engine VALIDATES your \
             claim against live CI before retiring the attempt:\n\n\
             ```\n\
             \"$BOSS_BIN\" engine ci mark-noop --attempt-id {attempt} --observed-sha <current-head-sha> --reason already-green\n\
             ```\n\n\
             The engine independently re-probes live CI for the PR's current head SHA. If every \
             required check is verified green, the attempt is retired and the parent unblocks — you are \
             **done, stop**. If CI is still red or pending, the command **fails** (non-zero exit) with \
             the live status and the attempt stays open: the failure is real, so continue below.\n\n",
            pr = attempt.pr_url,
            attempt = attempt.id,
        ));
    }

    if attempt.attempt_kind == "retrigger" {
        out.push_str("### Action: retrigger the failing build\n\n");
        out.push_str(
            "The engine has pre-classified this failure as infra (every failing check has \
             `conclusion ∈ {STARTUP_FAILURE, CANCELLED}`). No log read or code change is needed.\n\n",
        );
        out.push_str(
            "1. Re-run the failing build via the per-provider CLI (`bk build retry <build-id>` \
             for Buildkite or `gh run rerun <run-id> --failed` for GitHub Actions). The failing \
             check's `target_url` above carries the right id.\n\
             2. Call `\"$BOSS_BIN\" engine ci mark-retriggered --attempt-id <attempt-id> --new-id <new-build-or-run-id>` \
             so the engine records the new run id and stays out of the budget path. Do NOT call \
             `mark-failed` or push code.\n\
             3. Stop. The merge-poller will observe the re-run's outcome on the next sweep.\n\n",
        );
    } else if !trunk_eviction_without_evidence {
        out.push_str("### Action: rebase first, then fix\n\n");
        out.push_str(
            "Many CI failures on long-running PRs are caused by `main` moving. The cheapest \
             experiment is rebasing onto `main` HEAD before changing any code — if CI goes \
             green after the rebase, no fix-attempt slot is consumed.\n\n",
        );
        out.push_str("**Step 1 — Rebase locally onto the PR base, then validate before publishing**.\n\n");
        out.push_str(&format!(
            "```\n\
             {cube} workspace local-rebase --pr {pr_number}\n\
             # resolve from the base upward, run the build gate, then publish via cube pr update\n\
             ```\n\n",
            cube = boss_engine_worker_bin::WORKER_CUBE_INVOCATION,
            pr_number = attempt.pr_number,
        ));
        out.push_str(
            "**If the rebase produces conflicts on a stacked branch:** jj records conflicts \
             IN each commit independently — `jj git push` refuses to push ANY commit that \
             still contains a conflict, including ancestors. Resolving only the tip does NOT \
             clear ancestor conflicts. List conflicted commits and resolve from the base upward:\n\
             ```\n\
             # list conflicted commits\n\
             jj log -r '::<branch>' -T 'change_id ++ \" \" ++ description.first_line() ++ \" conflicts=\" ++ conflict ++ \"\\n\"'\n\
             # edit the lowest conflicted commit, fix it, repeat upward\n\
             jj edit <lowest-conflicted-change-id>\n\
             # verify: output must contain no 'true'\n\
             jj log -r '::<branch>' -T 'conflict ++ \"\\n\"'\n\
             ```\n\
             Always pass `-m \"…\"` to `jj describe`/`jj squash`/`jj commit`/`jj new` — \
             `EDITOR=false` in this environment; any command that opens an editor hard-fails.\n\n",
        );
        out.push_str(
            "Wait for the re-run's required checks to settle (`gh pr checks --watch`). Then:\n\n\
             - **If post-rebase CI is green**, call \
             `\"$BOSS_BIN\" engine ci mark-succeeded-via-rebase --attempt-id <attempt-id>`. The engine \
             independently re-probes live CI for the PR's current head SHA before honoring this — \
             calling it early or on a red head gets a rejection (non-zero exit), not a recorded \
             success, so actually wait for `--watch` to finish. On a verified-green response, stop; \
             the engine flips the attempt to `succeeded`, sets `consumes_budget = 0`, and decrements \
             `tasks.ci_attempts_used` so this attempt does not count against the PR's budget.\n\
             - **If post-rebase CI is still red**, continue to Step 2. The budget slot is now \
             consumed; this is the fix attempt the engine pre-classified.\n\n",
        );

        out.push_str("**Step 2 — Read the log, classify, fix, push.**\n\n");
        out.push_str("Engine-collected log excerpt (failing job tail):\n\n");
        match attempt.log_excerpt.as_deref().map(str::trim) {
            Some(tail) if !tail.is_empty() => {
                out.push_str("```\n");
                out.push_str(tail);
                out.push_str("\n```\n\n");
            }
            _ => {
                out.push_str(
                    "_The engine's pre-spawn log fetch did not produce an excerpt for this attempt. \
                     Use the ready-to-run commands above (`bk job log --pipeline …`) or \
                     `gh run view --log-failed --job <job-id>` (job id from the failing check URL)._\n\n",
                );
            }
        }
        out.push_str(
            "1. Classify the failure with `\"$BOSS_BIN\" engine ci classify --attempt-id <attempt-id> --class <tractable|flaky_or_infra|unfixable>`.\n   \
                - `tractable` → there's a clear code change that resolves it. Make it. Push.\n   ",
        );
        out.push_str(
            "- `flaky_or_infra` → the failure is environmental. Pivot to the retrigger playbook \
            (re-run the failing build via the provider CLI and call `mark-retriggered`).\n   ",
        );
        out.push_str(
            "- `unfixable` → the failure is real and out of scope. Call \
                `\"$BOSS_BIN\" engine ci mark-failed --attempt-id <attempt-id> --reason <reason>` \
                and stop. Do NOT push.\n",
        );
        out.push_str("2. No `test_command` context is available here; rely on CI to verify the push.\n");
        out.push_str(&format!(
            "3. Push your fix via step 5 of the revision directive (push to the parent branch \
                `{branch}`). The merge-poller will observe the new head sha and re-evaluate CI on \
                the next sweep — when green it flips the attempt to `succeeded` and unblocks the parent.\n\n",
            branch = if attempt.head_branch.is_empty() {
                "<branch>"
            } else {
                attempt.head_branch.as_str()
            },
        ));
    }

    out.push_str("### Stop conditions\n\n");
    out.push_str(
        "- **You are not adding scope.** The only allowed change is one that makes the failing \
         required checks pass (rebase, infra retrigger, or a focused fix).\n\
         - **Do not close the PR yourself.** Closing is the human's call.\n\
         - **Always pass `-m \"…\"` to `jj describe` / `jj squash`.** The worker \
         environment has no usable `$EDITOR`.\n\n",
    );
    out.push('\n');
    out
}

/// Templated prompt for the `ci_remediation` execution kind, retrigger path
/// only. `fix`-kind CI attempts now dispatch through the revision substrate
/// (`revision_implementation`); only `retrigger` (design Q6: no commit,
/// not revision-shaped) still uses this bespoke execution kind.
fn compose_ci_remediation_prompt(
    execution: &WorkExecution,
    work_item: &WorkItem,
    workspace_path: &Path,
    cube_change_id: Option<&str>,
    attempt: &CiRemediation,
    _test_command: Option<&str>,
    bazel_workspace: Option<bool>,
) -> String {
    let mut prompt = String::new();

    prompt.push_str(&format!(
        "## CI remediation: PR #{pr_num} ({kind}) — required checks failing\n\n",
        pr_num = attempt.pr_number,
        kind = attempt.attempt_kind,
    ));

    prompt.push_str(&format!("**PR**: {}\n", attempt.pr_url));
    if !attempt.head_branch.is_empty() {
        prompt.push_str(&format!("**Branch**: `{}`\n", attempt.head_branch));
    }
    prompt.push_str(&format!(
        "**Head sha at trigger**: `{}`\n",
        crate::work::merge_queue_rebounce_pr_head(&attempt.head_sha_at_trigger),
    ));
    prompt.push_str(&format!("**Workspace**: `{}`\n", workspace_path.display()));
    prompt.push_str(&format!("**Attempt id**: `{}`\n", attempt.id));
    prompt.push_str(&format!("**Execution id**: `{}`\n", execution.id));
    if let Some(change) = cube_change_id {
        prompt.push_str(&format!("**Local change**: `{change}`\n"));
    }
    prompt.push_str(&format!("**Task**: `{}`\n\n", work_item_name(work_item),));
    prompt.push_str(project_terms_directive().trim_start());

    if crate::work::queue_ci_evidence::queue_ci_verification_required(attempt) {
        prompt.push_str(&compose_queue_ci_fragment(attempt, bazel_workspace));
        prompt.push_str(check_bypass_prohibition_text());
        return prompt;
    }

    // Failing-check list — same JSON the engine seeded on the row at
    // detection time. Rendered as a bulleted summary; the worker has the
    // raw `failed_checks` field if it wants to read further.
    prompt.push_str("### Failing required checks\n\n");
    match render_failed_checks_markdown(&attempt.failed_checks) {
        Some(md) => prompt.push_str(&md),
        None => prompt.push_str(
            "_The engine did not record a parseable `failed_checks` blob for this attempt. \
             Read `gh pr checks` to enumerate the failing required checks before deciding the fix._\n",
        ),
    }
    prompt.push('\n');

    // If the failure already cleared, the worker can declare a
    // validated noop rather than retriggering a build that is no longer
    // red. The engine re-probes live CI before honoring it.
    //
    if attempt.failure_kind.as_deref() != Some("trunk_queue_eviction") {
        prompt.push_str("### If CI is already green (nothing to fix)\n\n");
        prompt.push_str(&format!(
            "Check the **current** required checks first (`gh pr checks {pr}`). If they are already \
             passing, declare it instead of retriggering — the engine validates the claim against live \
             CI before retiring the attempt:\n\n\
             ```\n\
             \"$BOSS_BIN\" engine ci mark-noop --attempt-id {attempt} --observed-sha <current-head-sha> --reason already-green\n\
             ```\n\n\
             Verified green → attempt retired, parent unblocked, you are done. Still red/pending → the \
             command fails (non-zero) and the attempt stays open; fall through to the retrigger playbook.\n\n",
            pr = attempt.pr_url,
            attempt = attempt.id,
        ));
    }

    // §Q4 retrigger playbook: every failure is unambiguous infra,
    // no log read needed, no code change.
    prompt.push_str("### Action: retrigger the failing build\n\n");
    prompt.push_str(
        "The engine has pre-classified this failure as infra (every failing check has \
         `conclusion ∈ {STARTUP_FAILURE, CANCELLED}`). No log read or code change is needed.\n\n",
    );
    prompt.push_str(
        "1. Re-run the failing build via the per-provider CLI (`bk build retry <build-id>` \
         for Buildkite or `gh run rerun <run-id> --failed` for GitHub Actions). The failing \
         check's `target_url` above carries the right id.\n\
         2. Call `\"$BOSS_BIN\" engine ci mark-retriggered --attempt-id <attempt-id> --new-id <new-build-or-run-id>` \
         so the engine records the new run id and stays out of the budget path. Do NOT call \
         `mark-failed` or push code.\n\
         3. Stop. The merge-poller will observe the re-run's outcome on the next sweep.\n\n",
    );

    prompt.push_str("### Stop conditions\n\n");
    prompt.push_str(
        "- **You are not adding scope.** The only allowed change is one that makes the failing \
         required checks pass (infra retrigger only — no code changes).\n\
         - **Do not close the PR yourself.** Closing is the human's call.\n\n",
    );
    prompt.push_str("Respond with concise markdown using exactly these sections:\n");
    prompt.push_str("## Summary\n## Validation\n## Open Questions\n");
    prompt
}

/// Build a block of ready-to-run `bk` CLI commands for every Buildkite
/// entry in the `failed_checks` JSON. Returns `None` when the JSON
/// contains no Buildkite entries or the target URLs lack enough
/// information to construct pre-filled commands.
///
/// Emits two commands per failing Buildkite job:
///   `bk build view <N> --pipeline <slug>`  — enumerate all jobs in the build
///   `bk job log --pipeline <slug> --build-number <N> <job-uuid>`
fn render_bk_log_commands(failed_checks_json: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Entry {
        target_url: String,
        provider: String,
        #[serde(default)]
        provider_job_id: Option<String>,
    }
    let entries: Vec<Entry> = serde_json::from_str(failed_checks_json).ok()?;

    let mut commands = String::new();
    for e in &entries {
        if e.provider != "buildkite" {
            continue;
        }
        let Some(pipeline) = parse_buildkite_pipeline_slug(&e.target_url) else {
            continue;
        };
        let Some(build_num) = parse_buildkite_build_id(&e.target_url) else {
            continue;
        };
        commands.push_str(&format!("bk build view {build_num} --pipeline {pipeline}\n",));
        match e.provider_job_id.as_deref() {
            Some(job_id) => {
                commands.push_str(&format!(
                    "bk job log --pipeline {pipeline} --build-number {build_num} {job_id}\n",
                ));
            }
            None => {
                commands.push_str(&format!(
                    "# (replace <job-uuid> with an id from `bk build view` above)\n\
                     bk job log --pipeline {pipeline} --build-number {build_num} <job-uuid>\n",
                ));
            }
        }
    }

    if commands.is_empty() {
        return None;
    }

    let mut out = String::new();
    out.push_str("### Ready-to-run Buildkite log commands\n\n");
    out.push_str(
        "`bk` is the Buildkite CLI. These commands are pre-filled with the \
         pipeline, build number, and job id — no argument guessing required:\n\n",
    );
    out.push_str("```\n");
    out.push_str(&commands);
    out.push_str("```\n\n");
    Some(out)
}

/// Render the `failed_checks` JSON blob (one entry per failing required
/// check at trigger time) as a small bulleted list for the worker
/// prompt. Returns `None` when the blob is missing or malformed — the
/// caller falls back to a generic instruction.
fn render_failed_checks_markdown(failed_checks_json: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Entry {
        name: String,
        conclusion: String,
        target_url: String,
        provider: String,
        #[serde(default)]
        provider_job_id: Option<String>,
        #[serde(default)]
        verification: Vec<crate::queue_ci_contract::RequiredRun>,
    }
    let entries: Vec<Entry> = serde_json::from_str(failed_checks_json).ok()?;
    if entries.is_empty() {
        return None;
    }
    let mut out = String::new();
    for e in &entries {
        out.push_str(&format!(
            "- `{name}` — {conclusion} ({provider}): {url}",
            name = e.name,
            conclusion = e.conclusion,
            provider = e.provider,
            url = e.target_url,
        ));
        if let Some(job_id) = e.provider_job_id.as_deref() {
            out.push_str(&format!(" (job `{job_id}`)"));
        }
        out.push('\n');
        for run in &e.verification {
            out.push_str(&format!(
                "  Required {:?} verification ({:?}): `{}`\n",
                run.kind, run.tool, run.command
            ));
        }
    }
    Some(out)
}

fn render_diagnosis_markdown(diagnosis: &ConflictDiagnosis) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Schema v{}. Base sha `{}`, dependent head sha `{}`.\n\n",
        diagnosis.schema_version, diagnosis.base_sha, diagnosis.head_sha,
    ));
    if let Some(err) = diagnosis.error.as_deref() {
        out.push_str(&format!(
            "_Engine-side probe failed: {err}. The list below may be incomplete; trust\n\
             `jj st` after the rebase as the source of truth._\n\n",
        ));
    }
    if diagnosis.files.is_empty() {
        if diagnosis.error.is_none() {
            out.push_str(
                "_No conflicted files reported by the engine's pre-spawn probe. The\n\
                 conflict may have been transient; run `jj rebase` and trust `jj st`._\n",
            );
        }
        return out;
    }
    out.push_str(&format!("Conflicted files ({}):\n\n", diagnosis.files.len()));
    for file in &diagnosis.files {
        out.push_str(&format!("- `{}` — {}", file.path, file.shape));
        if let Some(count) = file.marker_count {
            out.push_str(&format!(" ({count} marker block(s))"));
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
#[path = "prompt/compose_prompt_tests.rs"]
mod compose_prompt_tests;

#[cfg(test)]
#[path = "prompt/conflict_prompt_tests.rs"]
mod conflict_prompt_tests;
