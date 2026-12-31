//! Worker-spawn composition: [`compose_worker_spawn`] assembles the worker
//! prompt + resolved effort/model config ([`ComposedWorkerSpawn`]), fetching
//! PR review context and diffs for the `pr_review` path.

use std::path::Path;
pub mod application;

mod codex_review_sol;
mod compact_build;

#[cfg(test)]
mod agy_helium_review_flag_tests;
#[cfg(test)]
mod ci_release_tests;
#[cfg(test)]
mod experiment_arm_tests;
#[cfg(test)]
mod post_merge_slim_tests;
#[cfg(test)]
mod related_questions_tests;
#[cfg(test)]
#[path = "worker_spawn/tests.rs"]
mod tests;
#[cfg(test)]
mod traffic_split_tests;

use anyhow::Context as _;
use boss_engine_gh_invocation::gh_output;
use boss_gh_telemetry::{callers, scope as gh_scope};

#[cfg(test)]
use crate::effort::EffortResolutionSource;
use crate::effort::{
    PoolModelTier, ReviewSpawnRole, SpawnConfig, SpawnResolutionInput, is_ci_fix_standard_reasoning,
    lower_effort_floored_at_small, resolve_spawn_config_in, review_role_defaults,
};
use crate::structured_output::StructuredOutputKind;
use crate::work::{
    PinSource, REASON_ALLOCATION, REASON_ALLOCATION_OVERFLOW, REASON_CAPABILITY, REASON_LEGACY_PERCENTAGE,
    REASON_TRIAL, WorkDb, WorkExecution, WorkItem, resolve_honourable_pin,
};
use boss_execution_contracts::{PoolDispatchPolicy, REVIEW_GUIDE_DRIVER, pool_dispatch_policy_for_worker_id_with};
use boss_protocol::{
    EffortLevel, ExecutionKind, ProposalKind, ProposalState, ReasoningMode, ReviewBatchMember, ReviewBatchMemberRole,
    ReviewBatchMemberStatus, ReviewBatchPhase, ReviewBatchStatus, ReviewModelTier, ReviewReportProposalPayload,
    TaskKind,
};

use super::answer_agent_prompt::compose_answer_agent_prompt;
use super::progression_prompt::compose_progression_prompt;
use super::prompt::{
    ExecutionPromptParams, append_bazel_caching_rule, compose_execution_prompt, designated_output_kind,
    render_merge_order_preservation_lines, with_bazel_caching_rule,
};
use super::review_guide_prompt::compose_review_guide_prompt_in;
use super::work_item::{followup_pr_backlink_for_work_item, work_item_created_via, work_item_task_kind_enum};

/// Composed worker prompt + resolved effort/model config, the output of
/// [`compose_worker_spawn`].
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub struct ComposedWorkerSpawn {
    pub prompt_text: String,
    /// Build workflow selected during prompt composition, reused by launch guards.
    pub ci_build: bool,
    pub applications: crate::work::TreatmentApplications,
    /// Assignment evidence, unknown when an unconfigured remote launch has no history.
    pub evidence_arms: Option<String>,
    pub spawn_config: SpawnConfig,
    /// The designated structured-output path actually rendered into
    /// `prompt_text`, when this execution has one. `None` either because the
    /// execution kind has no designated payload ([`designated_output_kind`]
    /// returns `None`), or because a fallback branch degraded to the generic
    /// prompt without rendering it (e.g. an `automation_triage` execution
    /// whose automation row failed to resolve, or a `pr_review` execution
    /// whose producing task has no `pr_url` yet). Callers that need to
    /// assert the prompt actually carries a structured-output path (the
    /// remote spawn path swaps it for `$BOSS_STRUCTURED_OUTPUT`) must check
    /// this field rather than re-deriving the expected path from
    /// `designated_output_kind` alone — that alone can't tell a rendered
    /// path from a degraded fallback that never rendered one.
    pub embedded_output_path: Option<String>,
    /// Set when the review's design-doc read was skipped because GitHub API
    /// traffic is paused. Callers must not spawn the reviewer; they record a
    /// non-failure wait so the review can resume later.
    pub review_deferral: Option<String>,
}

/// Editorial + worker-proposal-seam knobs [`compose_worker_spawn`] threads
/// into prompt composition, bundled into one named struct (rather than
/// positional bools) so call sites state what they are setting. Each
/// `*_proposals_seam_enabled` field mirrors a feature flag of the same name
/// gating one seam of the worker-proposal-API migration; see
/// [`super::prompt::ExecutionPromptParams`]'s matching fields for what each
/// one does to the rendered prompt. Feature flags default OFF; the merge-review
/// policy is required so every caller explicitly chooses which checks are human-gated.
///
/// `automation_outcome_proposals_seam_enabled` is the odd one out: it does
/// not feed `ExecutionPromptParams` at all (triage executions render
/// [`crate::automation_triage::render_triage_preamble`] directly, bypassing
/// the standard prompt composition), and it ALSO gates the triage worker's
/// CLAUDE.md (`crate::automation_triage::render_triage_claude_md`, threaded
/// separately via `crate::worker_setup::WorkerSetupInput` — see
/// `runner::pane_spawn`'s spawn call site for where both are computed from
/// the same flag read).
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct WorkerSpawnOpts {
    pub review_signal_checks: fn(&str) -> &'static [&'static str],
    #[builder(default)]
    pub editorial_enabled: bool,
    #[builder(default)]
    pub max_embed_diff_lines: u64,
    #[builder(default)]
    pub automation_outcome_proposals_seam_enabled: bool,
    #[builder(default)]
    pub run_done_proposals_seam_enabled: bool,
    /// Internal selection shared by prompt and rules preparation; not a runtime flag.
    #[builder(default)]
    pub worker_terminal_protocol: crate::worker_setup::WorkerTerminalProtocol,
    /// Override for whether the execution workspace is a Bazel workspace.
    /// `None` means the composer probes `workspace_path` locally (and does
    /// not treat a missing path as non-Bazel). Remote (SSH) spawns set this
    /// from a marker probe on the execution host before composing.
    pub bazel_workspace: Option<bool>,
    /// Where the composer reads the repo's `BOSS.md` from, for the execution
    /// kinds that receive it (see [`crate::repo_guidance`]). `None` composes
    /// no block, which is also what happens for an unsupplied source in tests.
    pub repo_guidance: Option<std::sync::Arc<dyn crate::repo_guidance::RepoGuidanceSource>>,
    /// Leave that file out of `pr_review` / `pr_review_guide` prompts
    /// (the `review_prompt_omit_repo_guidance` flag).
    #[builder(default = true)]
    pub omit_review_repo_guidance: bool,
    /// Use explicit empty PR templates and manifest hints instead of probing local disk.
    #[builder(default)]
    pub remote_workspace: bool,
    /// The experiment arms this launch runs under, when pre-resolved by the
    /// caller (tests and remote spawns). Ignored when [`Self::feature_flags`]
    /// is `Some`, in which case composition resolves arms once the launch
    /// driver is known so driver-scoped experiments record `not_applicable`
    /// for inapplicable families.
    ///
    /// Composition turns the resolved set into plain prompt options and carries
    /// it on [`SpawnConfig::experiment_arms`], so the dispatch site and
    /// `worker_launch_options` see the exact same set.
    #[builder(default)]
    pub experiment_arms: crate::feature_flags::ExperimentArmSet,
    /// When `Some`, resolve launch experiment arms inside
    /// [`compose_worker_spawn`] after the launch driver is known, rather than
    /// using [`Self::experiment_arms`].
    pub feature_flags: Option<std::sync::Arc<crate::feature_flags::FeatureFlagsStore>>,
    /// Remote spawns leave [`Self::feature_flags`] unset so they do not enrol
    /// in experiments. Carry the waiting kill-switch snapshot here instead.
    /// True restores in-turn polling wording when native waiting is also off.
    #[builder(default)]
    pub restore_in_turn_polling: bool,
    /// Remote spawns leave [`Self::feature_flags`] unset so they do not enrol
    /// in experiments. Carry the waiting kill-switch snapshot here instead.
    /// True restores legacy waiting guidance; false (the default) is native.
    #[builder(default)]
    pub disable_native_command_waiting: bool,
    /// Override for GitHub history and diff fetches on solo delta re-review
    /// spawns. `None` uses the production `gh` helpers.
    pub delta_diff_source: Option<std::sync::Arc<dyn DeltaDiffSource>>,
}

/// Injectable GitHub history and diff fetcher for solo delta re-review spawns.
/// Production uses the `gh` helpers directly; tests inject a stub so
/// [`compose_worker_spawn`] exercises linear vs rewritten diff selection,
/// embedding caps, and `history_rewritten` wiring end to end.
#[async_trait::async_trait]
pub trait DeltaDiffSource: std::fmt::Debug + Send + Sync {
    async fn fetch_delta_history(&self, repo_slug: &str, last_sha: &str, target_sha: &str) -> DeltaHistory;
    async fn fetch_compare_diff(&self, repo_slug: &str, last_sha: &str, target_sha: &str) -> Option<String>;
    async fn fetch_pr_diff(&self, pr_url: &str) -> Option<String>;
    async fn fetch_remediation_diff(
        &self,
        _pr_url: &str,
        _approved_sha: &str,
        _target_sha: &str,
    ) -> Option<boss_engine_merge_intent_review::RemediationDiff> {
        None
    }
}

/// Fetch authoritative PR metadata for a reviewer worker's initial prompt.
///
/// Calls `gh pr view <pr_url> --json baseRefOid,headRefOid,files` and returns
/// a [`crate::pr_review::PrReviewContext`] on success. Returns `None` on any
/// network or parse error — callers fall back to the URL-only prompt
/// gracefully without blocking the spawn.
async fn fetch_pr_review_context(pr_url: &str) -> Option<crate::pr_review::PrReviewContext> {
    #[derive(serde::Deserialize)]
    struct PrViewResponse {
        #[serde(rename = "baseRefOid")]
        base_ref_oid: String,
        #[serde(rename = "headRefOid")]
        head_ref_oid: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        body: String,
        #[serde(default)]
        commits: Vec<PrCommit>,
        #[serde(default)]
        comments: Vec<PrComment>,
    }

    #[derive(serde::Deserialize)]
    struct PrCommit {
        #[serde(rename = "messageHeadline", default)]
        message_headline: String,
        #[serde(rename = "messageBody", default)]
        message_body: String,
    }

    #[derive(serde::Deserialize)]
    struct PrComment {
        #[serde(default)]
        body: String,
    }

    let pr_number = boss_github::pr_url::pr_number_from_url(pr_url)?;

    // Shellout + exit-code/parse boilerplate lives once in
    // `boss_github::pr_files`, shared with `design_detector.rs` and
    // `stacked_pr_structuring.rs`.
    let root =
        boss_github::pr_files::fetch_pr_view_json(pr_url, "baseRefOid,headRefOid,files,title,body,commits,comments")
            .await
            .map_err(|e| {
                tracing::warn!(
                    pr_url,
                    error = %e,
                    "fetch_pr_review_context: gh pr view failed; reviewer will use URL-only prompt",
                );
                e
            })
            .ok()?;

    let changed_files = boss_github::pr_files::parse_changed_file_paths(&root);

    let response: PrViewResponse = serde_json::from_value(root)
        .map_err(|e| {
            tracing::warn!(
                pr_url,
                error = %e,
                "fetch_pr_review_context: failed to parse gh pr view JSON",
            );
            e
        })
        .ok()?;

    // incident-002: deterministically scan the worker's *narrative*
    // surfaces (PR body, commit messages, PR comments) for supersession /
    // obsolescence language. When present, the reviewer is required to verify
    // a design-doc citation for each flagged claim. The diff itself is
    // deliberately excluded ("replace" is ubiquitous in source).
    let mut narrative = String::new();
    narrative.push_str(&response.body);
    narrative.push('\n');
    for c in &response.commits {
        narrative.push_str(&c.message_headline);
        narrative.push('\n');
        narrative.push_str(&c.message_body);
        narrative.push('\n');
    }
    for c in &response.comments {
        narrative.push_str(&c.body);
        narrative.push('\n');
    }
    let supersession_flags =
        crate::supersession_scan::hit_lines(&crate::supersession_scan::scan_supersession_language(&narrative));

    // Mechanical assist for the agent-isms "Boss-construct references"
    // sub-rule: deterministically sweep the PR's own title and description
    // (not commits/comments, which are not part of the sub-rule's scope) for
    // bare T<n>/P<n> tokens. The diff-added-lines half of the sweep is filled
    // in by the caller once the diff is fetched (see `compose_worker_spawn`).
    let mut boss_construct_refs = crate::boss_construct_scan::hit_lines(
        &crate::boss_construct_scan::scan_narrative_text(&response.title, "PR title"),
    );
    boss_construct_refs.extend(crate::boss_construct_scan::hit_lines(
        &crate::boss_construct_scan::scan_narrative_text(&response.body, "PR description"),
    ));

    Some(crate::pr_review::PrReviewContext {
        pr_number,
        base_sha: response.base_ref_oid,
        head_sha: response.head_ref_oid,
        changed_files,
        diff_content: None,
        // Filled in by the caller, which has the `WorkDb` handle needed to
        // resolve the review-cycle root for a revision-triggered pass.
        last_reviewed_sha: None,
        supersession_flags,
        // Filled in by the caller (the spawn path computes the merge-parent
        // deletion tripwire for conflict-resolution reviews — incident-002).
        merged_parent_deletions: Vec::new(),
        boss_construct_refs,
        remediation_review: None,
    })
}

/// Pure selection of how [`compose_worker_spawn`] fetches and embeds a review diff.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReviewDiffFetchPlan {
    gh_args: Vec<String>,
    exclude_lockfiles: bool,
    embed_in_post_merge_prompt: bool,
}

fn review_diff_fetch_plan(pr_url: &str, member_role: Option<ReviewBatchMemberRole>) -> ReviewDiffFetchPlan {
    let is_post_merge = member_role == Some(ReviewBatchMemberRole::PostMergeReviewer);
    ReviewDiffFetchPlan {
        // Always fetch the PR diff rather than a single commit via
        // `repos/{repo}/commits/{sha}`. After merge, `gh pr diff` is stable and
        // spans every commit in the PR across squash, merge-commit, and
        // multi-commit rebase merges (whereas `commits/{merge_commit_oid}`
        // returns only the final rebased commit for a rebase merge).
        gh_args: vec!["pr".to_owned(), "diff".to_owned(), pr_url.to_owned()],
        exclude_lockfiles: is_post_merge,
        embed_in_post_merge_prompt: is_post_merge,
    }
}

/// Fetch a PR diff using the selected `gh` arguments.
///
/// Returns the full diff text on success. Returns `None` on any error —
/// callers fall back gracefully (reviewer fetches the diff itself). The
/// caller is responsible for deciding whether the diff is small enough to
/// embed.
async fn fetch_pr_diff(pr_url: &str, args: &[&str]) -> Option<String> {
    let output = gh_scope(callers::WORKER_SPAWN, gh_output(args)).await.ok()?;

    if !output.status.success() {
        tracing::warn!(
            pr_url,
            stderr = %String::from_utf8_lossy(&output.stderr).trim(),
            "fetch_pr_diff: diff fetch failed; reviewer will fetch diff itself",
        );
        return None;
    }

    String::from_utf8(output.stdout)
        .map_err(|e| {
            tracing::warn!(
                pr_url,
                error = %e,
                "fetch_pr_diff: diff output is not valid UTF-8",
            );
            e
        })
        .ok()
}

/// Fetch the raw unified diff between two commits via GitHub's compare API
/// (`gh api repos/<slug>/compare/<base>...<head> -H Accept: application/vnd.github.diff`).
///
/// Returns `None` on any error so callers degrade gracefully to the explicit
/// compare / `jj diff` instructions in the delta re-review prompt.
async fn fetch_compare_diff(repo_slug: &str, base_sha: &str, head_sha: &str) -> Option<String> {
    let endpoint = boss_github::compare::gh_compare_endpoint(repo_slug, base_sha, head_sha);
    let output = gh_scope(
        callers::WORKER_SPAWN,
        gh_output(&["api", &endpoint, "-H", "Accept: application/vnd.github.diff"]),
    )
    .await
    .ok()?;

    if !output.status.success() {
        tracing::warn!(
            repo_slug,
            base_sha,
            head_sha,
            stderr = %String::from_utf8_lossy(&output.stderr).trim(),
            "fetch_compare_diff: gh api compare diff failed; reviewer will fetch delta diff itself",
        );
        return None;
    }

    String::from_utf8(output.stdout)
        .map_err(|e| {
            tracing::warn!(
                repo_slug,
                base_sha,
                head_sha,
                error = %e,
                "fetch_compare_diff: compare diff output is not valid UTF-8",
            );
            e
        })
        .ok()
}

/// Whether `last_reviewed_sha..target_sha` is a clean linear continuation, so
/// that GitHub's compare diff is exactly what changed since the last review.
///
/// GitHub's `base...head` compare diffs from `merge-base(base, head)`. That
/// equals `base` only when `base` is an ancestor of `head` (status `ahead` or
/// `identical`). After a rebase or force-push the status is `diverged`/`behind`
/// and the diff would hide removals relative to the reviewed head or drag in
/// upstream changes. A merge commit in the range (main merged into the branch)
/// also pulls base-branch changes into an otherwise `ahead` range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeltaHistory {
    Linear,
    Rewritten,
}

/// Parse the `<status>\t<merge-commit-count>` projection produced by
/// [`fetch_delta_history`]. Anything unparseable counts as rewritten, so the
/// reviewer falls back to the full PR diff instead of a possibly wrong delta.
fn classify_delta_history(projection: &str) -> DeltaHistory {
    let mut parts = projection.trim().split('\t');
    let status = parts.next().unwrap_or("");
    let merge_commits = parts.next().and_then(|n| n.trim().parse::<u64>().ok());
    match (status, merge_commits) {
        ("ahead" | "identical", Some(0)) => DeltaHistory::Linear,
        _ => DeltaHistory::Rewritten,
    }
}

/// Ask GitHub whether `last_sha` is still a linear ancestor of `target_sha`
/// with no base-branch merge in between. Fails closed to `Rewritten`.
async fn fetch_delta_history(repo_slug: &str, last_sha: &str, target_sha: &str) -> DeltaHistory {
    const PROJECTION: &str =
        r#"[.status, ([.commits[]? | select((.parents | length) > 1)] | length | tostring)] | join("\t")"#;
    match boss_github::compare::gh_compare_jq(repo_slug, last_sha, target_sha, PROJECTION).await {
        Ok(out) => classify_delta_history(&out),
        Err(err) => {
            tracing::warn!(
                repo_slug,
                last_sha,
                target_sha,
                error = %err,
                "fetch_delta_history: compare status unavailable; treating history as rewritten",
            );
            DeltaHistory::Rewritten
        }
    }
}

/// The row-derived inputs that decide a worker's *model* (not its driver or
/// effort), after execution-kind policy has been applied.
///
/// Most kinds model off the work item they run for: its pin, its
/// reasoning mode, its kind. A progression run is the exception. It is short
/// triage that acts through restricted verbs on whatever item is stuck, so
/// it asks for the driver's cheap standard tier and ignores the item's
/// model pin, reasoning mode and kind. Otherwise an `investigation` item
/// would hand its progression run the design/investigation tier (Fable on
/// Claude).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ModelSelectionInputs<'a> {
    model_override: Option<&'a str>,
    pool_model_tier: Option<PoolModelTier>,
    kind: Option<&'a TaskKind>,
    reasoning: Option<ReasoningMode>,
}

fn model_selection_inputs<'a>(
    execution_kind: &ExecutionKind,
    pool_model_tier: Option<PoolModelTier>,
    row_model_override: Option<&'a str>,
    work_item_kind: Option<&'a TaskKind>,
    row_reasoning: Option<ReasoningMode>,
) -> ModelSelectionInputs<'a> {
    if *execution_kind == ExecutionKind::Progression {
        ModelSelectionInputs {
            model_override: None,
            pool_model_tier: Some(PoolModelTier::Standard),
            kind: None,
            reasoning: None,
        }
    } else {
        ModelSelectionInputs {
            model_override: row_model_override,
            pool_model_tier,
            kind: work_item_kind,
            reasoning: row_reasoning,
        }
    }
}

/// Drop a live task/product driver pin that cannot clear the capability gate
/// for `(task_kind, execution_kind)`, returning the next-precedence pin (or
/// `None`) so spawn falls through to allocation / the engine default.
///
/// Same substitution shape the review-pool pin already uses:
/// a source that cannot honour the dispatch is dropped rather than hard-
/// failing the worker. Without this, a product whose `default_driver` is
/// codex/grok (or a row with an explicit `--driver` pin) would refuse to
/// spawn `ConflictResolution` / `CiRemediation` workers at the capability
/// gate — those kinds require `CommandOutcomeObservation`, which only
/// claude declares today.
///
/// Logs each substitution so an operator can see their pin was not
/// honoured for that one execution.
fn yield_pins_that_fail_capability_gate<'a>(
    execution_id: &str,
    execution_kind: &ExecutionKind,
    task_kind: Option<&TaskKind>,
    task_driver: Option<&'a str>,
    product_default_driver: Option<&'a str>,
    design_or_investigation_tier: bool,
) -> (Option<&'a str>, Option<&'a str>) {
    let Some(task_kind) = task_kind else {
        return (task_driver, product_default_driver);
    };
    let task_trimmed = task_driver.map(str::trim).filter(|s| !s.is_empty());
    let product_trimmed = product_default_driver.map(str::trim).filter(|s| !s.is_empty());
    match resolve_honourable_pin(
        task_trimmed,
        product_trimmed,
        Some(task_kind),
        execution_kind,
        design_or_investigation_tier,
    ) {
        Some((pin, PinSource::Task)) => (Some(pin), product_trimmed),
        Some((pin, PinSource::Product)) => {
            if let Some(dropped) = task_trimmed {
                tracing::info!(
                    execution_id = %execution_id,
                    execution_kind = %execution_kind,
                    pinned_driver = %dropped,
                    pin_source = PinSource::Task.as_str(),
                    "dropping driver pin that fails the capability gate for this execution kind; \
                     falling through to product/allocation/engine default",
                );
            }
            (None, Some(pin))
        }
        None => {
            if let Some(dropped) = task_trimmed {
                tracing::info!(
                    execution_id = %execution_id,
                    execution_kind = %execution_kind,
                    pinned_driver = %dropped,
                    pin_source = PinSource::Task.as_str(),
                    "dropping driver pin that fails the capability gate for this execution kind; \
                     falling through to product/allocation/engine default",
                );
            }
            if let Some(dropped) = product_trimmed {
                tracing::info!(
                    execution_id = %execution_id,
                    execution_kind = %execution_kind,
                    pinned_driver = %dropped,
                    pin_source = PinSource::Product.as_str(),
                    "dropping product default driver that fails the capability gate or lacks the \
                     design/investigation tier model for this execution; falling through to the \
                     recorded allocation",
                );
            }
            (None, None)
        }
    }
}

/// Model/driver compatibility gate. Returns an error naming both the driver
/// and the model when `model` is not one `driver_descriptor`'s
/// [`crate::driver::ModelMenu::accepts_model`] accepts, including hosted models
/// whose native owner is another driver.
///
/// A separate, standalone function (rather than inlined at the
/// [`compose_worker_spawn`] call site) so it can be exercised directly by
/// unit tests without standing up the full async prompt-composition
/// machinery — see the `model_driver_gate_tests` module below.
fn check_model_driver_compatibility(
    driver_descriptor: &crate::driver::DriverDescriptor,
    model: &str,
) -> anyhow::Result<()> {
    if driver_descriptor.model_menu.accepts_model(model) {
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "model/driver gate: resolved model {model:?} is not valid for driver {:?} ({}); \
             refusing to dispatch a mismatched pair instead of letting the CLI reject it after spawn",
            driver_descriptor.name,
            driver_descriptor.label,
        ))
    }
}

/// Load every leaf report the engine has accepted for `batch_id`, paired with
/// which leaf produced it, for embedding in the supervisor's initial prompt.
///
/// Sourced from each leaf member's `report_proposal_id` pointer into its
/// accepted (`applied`) `review_report` proposal — never re-derived from a
/// transcript, matching the batch-review contract that transcript recovery is
/// unavailable for batch members. A member with no `report_proposal_id` (it
/// exhausted its retry without reporting) is simply omitted; the supervisor
/// prompt names the gap explicitly instead of silently listing an empty
/// report for it.
fn load_batch_leaf_reports(
    work_db: &WorkDb,
    cycle_root_id: &str,
    batch_id: &str,
) -> anyhow::Result<Vec<crate::pr_review::SupervisorReportInput>> {
    let members = work_db
        .review_batch_members(batch_id)
        .with_context(|| format!("loading members of review batch {batch_id}"))?;
    let proposals = work_db
        .list_worker_proposals_for_work_item(
            cycle_root_id,
            Some(ProposalKind::ReviewReport),
            Some(ProposalState::Applied),
        )
        .with_context(|| format!("loading accepted review-report proposals for work item {cycle_root_id}"))?;

    let reported_member_count = members
        .iter()
        .filter(|member| member.status == ReviewBatchMemberStatus::Reported)
        .count();

    let mut reports = Vec::new();
    for member in &members {
        let Some(role) = crate::pr_review::SupervisorSourceRole::from_member_role(member.role) else {
            continue;
        };
        let Some(proposal_id) = member.report_proposal_id.as_deref() else {
            continue;
        };
        let Some(proposal) = proposals.iter().find(|proposal| proposal.id == proposal_id) else {
            tracing::warn!(
                member_id = member.id,
                proposal_id,
                "review batch member has a report_proposal_id but no matching applied \
                 review_report proposal was found for its work item; the supervisor prompt \
                 will not see this leaf's report",
            );
            continue;
        };
        let payload: ReviewReportProposalPayload = serde_json::from_str(&proposal.payload_json)
            .with_context(|| format!("parsing accepted review-report proposal {proposal_id} payload"))?;
        if payload.batch_id != batch_id {
            tracing::warn!(
                member_id = member.id,
                proposal_id,
                payload_batch_id = payload.batch_id,
                expected_batch_id = batch_id,
                "review batch member's report_proposal_id resolved to a proposal for a \
                 different batch_id; the supervisor prompt will not see this leaf's report",
            );
            continue;
        }
        let report: crate::pr_review::ReviewerReport = serde_json::from_value(payload.report)
            .with_context(|| format!("parsing accepted review-report proposal {proposal_id} report body"))?;
        reports.push(crate::pr_review::SupervisorReportInput { role, report });
    }
    if reports.len() < reported_member_count {
        anyhow::bail!(
            "review batch {batch_id} has {reported_member_count} member(s) with status `reported`, but only \
             {} of their accepted review-report proposals could be loaded; refusing to render a supervisor \
             prompt that would misreport a lookup gap as \"that reviewer did not report\"",
            reports.len(),
        );
    }
    Ok(reports)
}

/// Render the supervisor's initial consolidation prompt for a review batch from
/// the accepted leaf reports persisted for it. This is the single production
/// path the supervisor spawn uses; tests call it to prove leaf reports (for
/// example an agy leaf's) reach the consolidation input.
pub fn render_batch_supervisor_prompt(
    work_db: &WorkDb,
    cycle_root_id: &str,
    review_brief: &crate::pr_review::ReviewBriefPacket,
    destination: &crate::pr_review::ReviewerReportDestination,
    repo_slug: &str,
) -> anyhow::Result<String> {
    render_batch_supervisor_prompt_with_remediation(work_db, cycle_root_id, review_brief, destination, repo_slug, None)
}

fn render_batch_supervisor_prompt_with_remediation(
    work_db: &WorkDb,
    cycle_root_id: &str,
    review_brief: &crate::pr_review::ReviewBriefPacket,
    destination: &crate::pr_review::ReviewerReportDestination,
    repo_slug: &str,
    remediation_review: Option<&crate::pr_review::RemediationReviewContext>,
) -> anyhow::Result<String> {
    let reports = load_batch_leaf_reports(work_db, cycle_root_id, &destination.batch_id)
        .context("loading accepted leaf reports for supervisor prompt")?;
    let mut configured_roles = work_db
        .review_batch_members(&destination.batch_id)?
        .iter()
        .filter_map(|member| crate::pr_review::SupervisorSourceRole::from_member_role(member.role))
        .collect::<Vec<_>>();
    configured_roles.dedup();
    Ok(crate::pr_review::render_supervisor_initial_prompt_with_remediation(
        review_brief,
        destination,
        &reports,
        &configured_roles,
        repo_slug,
        remediation_review,
    ))
}

/// Batch members carry the exact policy chosen when the immutable target was
/// created. This intentionally bypasses review-pool Claude/strong defaults so
/// a leaf remains on its assigned provider even if task settings change later.
///
/// Supervisors always use the driver's Balanced review tier, regardless of the
/// batch profile persisted in the member row. Every non-supervisor agy member
/// re-resolves its family from the live descriptor at compose time so
/// `agy_helium_default` can revert queued, quota-parked, recovery-moved, and
/// retried members without a database edit. Compose is the launch, so this
/// rewrite is independent of execution `started_at` (dispatch stamps that
/// before compose). Other leaf reviewers keep their assigned models; the
/// launch record carries the model that actually ran.
///
/// Post-merge reviewers always run at `medium` effort rather than the batch's
/// persisted ordinary policy. A Claude post-merge reviewer always resolves to
/// the driver's Balanced review tier (Sonnet) instead of its persisted Strong
/// tier (Opus). Supervisors, pre-merge reviewers, and non-Claude members are
/// unaffected.
///
/// `codex_review_model` is present only for a treated Codex Light/Standard
/// pre-merge leaf. It overrides the model without changing persisted effort.
fn resolve_batch_reviewer_spawn(
    registry: &crate::driver::DriverRegistry,
    member: &ReviewBatchMember,
    work_item_kind: Option<&TaskKind>,
    codex_review_model: Option<&str>,
    single_reviewer: bool,
) -> anyhow::Result<SpawnConfig> {
    let effort = member.provider_effort.parse::<EffortLevel>().map_err(|error| {
        anyhow::anyhow!(
            "invalid persisted review batch effort {:?}: {error}",
            member.provider_effort
        )
    })?;
    let role_defaults = review_role_defaults(member.role.into());
    let effort = role_defaults.fixed_effort.unwrap_or(effort);
    let is_post_merge = member.role == ReviewBatchMemberRole::PostMergeReviewer;
    let is_claude = member.requested_driver == boss_protocol::DRIVER_SLUG_CLAUDE;
    let live_agy_model =
        crate::driver::live_agy_review_member_model(member.requested_driver.as_str(), member.role, single_reviewer);
    let model = codex_review_model.unwrap_or_else(|| match registry.get(member.requested_driver.as_str()) {
        Some(driver) if member.role == ReviewBatchMemberRole::Supervisor => {
            let tier = role_defaults
                .model_tier
                .expect("supervisor role defines a review model tier");
            (driver.descriptor().model_menu.review_model_for_tier)(tier)
        }
        Some(driver) if is_post_merge && is_claude => {
            (driver.descriptor().model_menu.review_model_for_tier)(ReviewModelTier::Balanced)
        }
        _ => live_agy_model.unwrap_or(member.resolved_model.as_str()),
    });
    let input = SpawnResolutionInput::builder()
        .effort_level(effort)
        .model_override(model)
        .task_driver(member.requested_driver.as_str())
        .maybe_kind(work_item_kind)
        .build();
    let mut config = resolve_spawn_config_in(registry, &input)
        .map_err(|error| anyhow::anyhow!("review batch effort/model resolution: {error}"))?;
    role_defaults.apply_effort_source(&mut config);
    Ok(config)
}

/// Shared inputs for the main-pool (and review-pool) spawn
/// resolution pipeline in [`compose_worker_spawn`].
#[derive(bon::Builder)]
struct MainPoolSpawnParams<'a> {
    execution: &'a WorkExecution,
    work_item: &'a WorkItem,
    work_item_kind: Option<&'a TaskKind>,
    pool_policy: Option<PoolDispatchPolicy>,
    row_effort: Option<EffortLevel>,
    row_model_override: Option<&'a str>,
    row_driver: Option<&'a str>,
    row_reasoning: Option<ReasoningMode>,
    #[builder(default)]
    row_design_reasoning_effort_xhigh: bool,
    product_default_model: Option<&'a str>,
    product_default_driver: Option<&'a str>,
    allocated_driver: Option<&'a str>,
    #[builder(default = true)]
    unpin_automation_triage: bool,
}

/// Pure predicate check shared by treatment selection and launch-time
/// `work_runs.experiment_matches` recording, evaluated against un-overridden
/// launch inputs (independent of arm) so matching treatment and control runs
/// are identified identically.
fn run_matches_experiment_predicate(
    predicate: crate::feature_flags::ExperimentRunPredicate,
    driver: &str,
    execution_kind: &ExecutionKind,
    work_item_kind: Option<&TaskKind>,
    created_via: Option<&str>,
    row_reasoning: Option<ReasoningMode>,
) -> bool {
    match predicate {
        crate::feature_flags::ExperimentRunPredicate::CiFixStandardReasoning => {
            is_ci_fix_standard_reasoning(Some(execution_kind), created_via, row_reasoning)
        }
        crate::feature_flags::ExperimentRunPredicate::CodexStandardReasoning => {
            driver == boss_protocol::DRIVER_SLUG_CODEX
                && boss_engine_effort::is_codex_standard_reasoning_work(
                    Some(execution_kind),
                    work_item_kind,
                    row_reasoning,
                )
        }
    }
}

/// Sorted keys of registered experiments whose run-level predicate this launch
/// matches, evaluated against the un-overridden launch inputs.
fn matched_experiment_predicates(
    driver: &str,
    execution_kind: &ExecutionKind,
    work_item_kind: Option<&TaskKind>,
    created_via: Option<&str>,
    row_reasoning: Option<ReasoningMode>,
) -> Vec<String> {
    let mut matched: Vec<String> = crate::feature_flags::EXPERIMENT_REGISTRY
        .iter()
        .filter_map(|spec| {
            let predicate = spec.focus.run_predicate?;
            run_matches_experiment_predicate(
                predicate,
                driver,
                execution_kind,
                work_item_kind,
                created_via,
                row_reasoning,
            )
            .then(|| spec.key.to_owned())
        })
        .collect();
    matched.sort();
    matched.dedup();
    matched
}

/// Single main-pool spawn-config resolution pipeline used both to determine
/// the launch driver for experiment applicability and to produce the final
/// [`SpawnConfig`], ensuring the two can never drift apart.
fn resolve_main_pool_spawn_config(
    registry: &crate::driver::DriverRegistry,
    params: &MainPoolSpawnParams<'_>,
    ci_fix_standard_tier_v2: bool,
    codex_reasoning_effort: bool,
    applications: &mut crate::work::TreatmentApplications,
) -> anyhow::Result<SpawnConfig> {
    let is_unpinned_triage = params.unpin_automation_triage && params.execution.kind == ExecutionKind::AutomationTriage;
    let (row_effort, row_reasoning) = if is_unpinned_triage {
        let (effort, reasoning) = boss_engine_effort::automation_triage_model_defaults();
        (Some(effort), Some(reasoning))
    } else {
        (params.row_effort, params.row_reasoning)
    };
    // The `ci_fix_standard_tier_v2` treatment: an engine-minted CI-fix revision
    // carrying failing-check evidence (minted with `ReasoningMode::Standard`)
    // steps down one effort level (floored at `small`), keeping the same model
    // tier and reasoning. Applying the step-down here, from the arm this same
    // launch records, keeps the launch record and executed effort in lockstep
    // across flag flips and kill-switch stops on retry.
    let ci_fix_v2_matches = is_ci_fix_standard_reasoning(
        Some(&params.execution.kind),
        work_item_created_via(params.work_item),
        row_reasoning,
    );
    let effective_effort = if ci_fix_standard_tier_v2 && ci_fix_v2_matches {
        row_effort.map(lower_effort_floored_at_small)
    } else {
        row_effort
    };
    let ci_fix_v2_applied = ci_fix_standard_tier_v2 && ci_fix_v2_matches && effective_effort != params.row_effort;
    let ci_fix_v2_reason = if !ci_fix_v2_matches {
        "not_evidence_ci_fix"
    } else {
        "effort_at_floor"
    };
    application::decision(
        applications,
        crate::feature_flags::CI_FIX_STANDARD_TIER_V2_EXPERIMENT,
        ci_fix_v2_applied,
        Some("model"),
        ci_fix_v2_reason,
    );
    let model_inputs = model_selection_inputs(
        &params.execution.kind,
        params.pool_policy.map(|p| p.model_tier),
        params.row_model_override,
        params.work_item_kind,
        row_reasoning,
    );
    // Main-pool only: a live pin that the capability gate will refuse for
    // this execution kind yields to allocation / the engine default rather
    // than hard-failing `compose_worker_spawn`. Pool workers already ignore
    // row pins via `pool_policy_driver`, so they skip this yield.
    // Automation triage has no task pin and must not inherit a product
    // default when unpinned: the traffic split picked its driver.
    let (effective_task_driver, effective_product_default_driver) = if is_unpinned_triage {
        (None, None)
    } else if params.pool_policy.is_some() {
        (params.row_driver, params.product_default_driver)
    } else {
        yield_pins_that_fail_capability_gate(
            &params.execution.id,
            &params.execution.kind,
            params.work_item_kind,
            params.row_driver,
            params.product_default_driver,
            boss_engine_effort::is_design_or_investigation_tier(model_inputs.kind, model_inputs.reasoning),
        )
    };
    let spawn_input = SpawnResolutionInput::builder()
        .execution_kind(&params.execution.kind)
        .maybe_created_via(work_item_created_via(params.work_item))
        // Effort always comes from the owning row, for pool and main-pool workers alike.
        // For the review pool this is deliberate: capability comes from the pool's
        // strong model tier below, while effort stays proportional to the likely material to
        // inspect instead of raising every small review's spend. The automated-reviewer
        // design §5 defines that override; §10 keeps production effort/model selection unchanged.
        // `resolve_spawn_config` documents their independent precedence, and
        // `pool_override_does_not_change_effort_or_addendum` pins the separation.
        // For PR reviews this is only a size proxy, not a claim that small
        // diffs are low risk: the rubric applies the same correctness bar at
        // every level. Automation triage uses the cheap-tier defaults
        // (`automation_triage_model_defaults`) instead of a pool model tier.
        .maybe_effort_level(effective_effort)
        .maybe_model_override(model_inputs.model_override)
        .maybe_pool_model_override(model_inputs.pool_model_tier)
        .maybe_product_default_model((!is_unpinned_triage).then_some(params.product_default_model).flatten())
        .maybe_task_driver(effective_task_driver)
        .maybe_product_default_driver(effective_product_default_driver)
        .maybe_pool_policy_driver(params.pool_policy.map(|policy| policy.driver))
        .maybe_allocated_driver(params.allocated_driver)
        .maybe_kind(model_inputs.kind)
        .maybe_reasoning(model_inputs.reasoning)
        .design_reasoning_effort_xhigh(params.row_design_reasoning_effort_xhigh)
        .codex_reasoning_effort(codex_reasoning_effort)
        .build();
    let mut evidence = boss_engine_effort::SpawnExperimentEvidence::default();
    let config =
        boss_engine_effort::resolve_spawn_config_in_with_experiment_evidence(registry, &spawn_input, &mut evidence)
            .map_err(|error| anyhow::anyhow!("effort/model resolution: {error}"))?;
    application::decision(
        applications,
        crate::feature_flags::CODEX_REASONING_EFFORT_EXPERIMENT,
        evidence.codex_reasoning_effort_reason.is_none(),
        Some("model"),
        evidence.codex_reasoning_effort_reason.unwrap_or(""),
    );
    Ok(config)
}

/// The enforced-fixed Astra profile for every `pr_review_guide` execution:
/// driver `codex`, model `gpt-6-astra`, `EffortLevel::Medium` (which
/// `codex_effort_value_for_level` maps to provider `"high"`). Bypasses task/
/// product driver and model defaults entirely — unlike every other kind,
/// this one's model policy is not configurable per task or product. Verifies
/// the resolved configuration is EXACTLY what was requested before letting
/// the worker spawn: a missing driver, an unsupported effort value, an
/// unavailable model, or any other silent fallback from the requested
/// configuration must fail the spawn (a retryable pre-start failure through
/// the normal execution retry path) rather than quietly run at a different
/// model/effort. See design "Generation and read-only enforcement".
const REVIEW_GUIDE_DEFAULTS: crate::effort::ReviewRoleDefaults = review_role_defaults(ReviewSpawnRole::Guide);
const REVIEW_GUIDE_MODEL: &str = match REVIEW_GUIDE_DEFAULTS.fixed_model {
    Some(model) => model,
    None => panic!("review guide role must define a fixed model"),
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReviewGuideProfile {
    effort: EffortLevel,
    effort_value: &'static str,
}

const REVIEW_GUIDE_PROFILE: ReviewGuideProfile = ReviewGuideProfile {
    effort: match REVIEW_GUIDE_DEFAULTS.fixed_effort {
        Some(effort) => effort,
        None => panic!("review guide role must define a fixed effort"),
    },
    effort_value: "medium",
};

fn resolve_review_guide_spawn_config(
    registry: &crate::driver::DriverRegistry,
    profile: ReviewGuideProfile,
) -> anyhow::Result<SpawnConfig> {
    let input = SpawnResolutionInput::builder()
        .effort_level(profile.effort)
        .model_override(REVIEW_GUIDE_MODEL)
        .task_driver(REVIEW_GUIDE_DRIVER)
        .build();
    let mut config = resolve_spawn_config_in(registry, &input)
        .map_err(|error| anyhow::anyhow!("review-guide Astra profile resolution: {error}"))?;
    ensure_review_guide_profile(&config, profile)?;
    REVIEW_GUIDE_DEFAULTS.apply_effort_source(&mut config);
    Ok(config)
}

/// The security-relevant assertion that a review-guide spawn refuses any
/// driver/model/effort fallback. Split out so tests can exercise each
/// refusal without swapping the production registry.
fn ensure_review_guide_profile(config: &SpawnConfig, profile: ReviewGuideProfile) -> anyhow::Result<()> {
    anyhow::ensure!(
        config.driver == REVIEW_GUIDE_DRIVER,
        "review-guide Astra profile refused: resolved driver `{}`, expected `{REVIEW_GUIDE_DRIVER}` \
         (no fallback to another driver is permitted for this execution kind)",
        config.driver,
    );
    anyhow::ensure!(
        config.model == REVIEW_GUIDE_MODEL,
        "review-guide Astra profile refused: resolved model `{}`, expected `{REVIEW_GUIDE_MODEL}` \
         (no fallback to another model is permitted for this execution kind)",
        config.model,
    );
    anyhow::ensure!(
        config.effort_value == Some(profile.effort_value),
        "review-guide Astra profile refused: resolved effort value {:?}, expected exactly {:?}",
        config.effort_value,
        profile.effort_value,
    );
    Ok(())
}

/// Effort-level prompt addenda tell the worker to plan files it will
/// touch and start editing. That framing is implementation-only.
///
/// Restricted worker kinds — [`crate::worker_setup::WorkerKind::Reviewer`],
/// [`crate::worker_setup::WorkerKind::Triage`],
/// [`crate::worker_setup::WorkerKind::AnswerAgent`] — are read-only or
/// decision-only. Prepending the addendum would contradict their mandate
/// (the observed failure: a reviewer prompt opened with "Begin with a
/// written plan… Identify the files you expect to touch").
///
/// Effort resolution is unchanged: `SpawnConfig.prompt_addendum` still
/// reflects the level. This is the single prepend gate, keyed off the
/// same exhaustive [`crate::worker_setup::worker_kind_for_execution`]
/// mapping that already classifies implementing vs restricted kinds.
fn prompt_addendum_to_prepend(kind: &ExecutionKind, addendum: Option<&'static str>) -> Option<&'static str> {
    match crate::worker_setup::worker_kind_for_execution(kind) {
        crate::worker_setup::WorkerKind::Standard => addendum,
        crate::worker_setup::WorkerKind::Reviewer
        | crate::worker_setup::WorkerKind::Triage
        | crate::worker_setup::WorkerKind::AnswerAgent
        | crate::worker_setup::WorkerKind::Progression
        | crate::worker_setup::WorkerKind::ReviewGuide => None,
    }
}

/// Per-execution prompt + spawn-config composition shared by every
/// worker transport.
///
/// [`PaneSpawnRunner`] (local tmux panes) and
/// `host_adapter::SshHostAdapter` (remote SSH workers) both call
/// this so the two launch paths hand the worker a byte-identical prompt
/// and resolve the same effort/model knobs (design §Q3). It gathers the
/// per-execution collaborator context (parent project, merge-conflict /
/// CI-remediation attempt, crash-recovery branch, automation-triage
/// preamble), composes the prompt via [`compose_execution_prompt`], then
/// prepends the effort addendum and the product dispatch preamble exactly
/// as the local runner historically did.
///
/// Transport-agnostic: it reads only from `work_db` (and, for `pr_review`
/// executions, calls `gh pr view` to pre-fetch the PR metadata for the
/// reviewer's initial prompt).
pub async fn compose_worker_spawn(
    work_db: &WorkDb,
    worker_id: &str,
    execution: &WorkExecution,
    work_item: &WorkItem,
    workspace_path: &Path,
    cube_change_id: Option<&str>,
    // Bundled (rather than a run of positional bools) to keep the parameter
    // count under clippy::too_many_arguments AND so call sites name what
    // they set instead of relying on positional order — a transposed pair
    // of seam flags here would compile silently and mis-gate a prompt.
    editorial_opts: WorkerSpawnOpts,
) -> anyhow::Result<ComposedWorkerSpawn> {
    // Validate provenance before dispatch and give it directly to the worker.
    // Both local and remote spawns use this prompt; cube stays a plain launcher.
    //
    // The provenance check inside `followup_pr_backlink_for_work_item` must
    // run unconditionally for every execution kind: it is where the hard-fail
    // lives for a `TaskKind::Followup` work item with a missing origin PR
    // number, a non-positive number, or a remote URL that doesn't parse as a
    // github.com slug (see `work_item.rs`'s doc comment — the contract keys
    // on durable origin provenance, not on execution kind). Only whether the
    // resulting backlink text is appended to the prompt is gated on worker
    // kind: a Standard-kind worker (this includes CiRemediation, which maps
    // to `WorkerKind::Standard` and can push branches/open PRs like any
    // other implementing worker) is the one that actually runs `cube pr
    // create`/`pr update --body-file`, while PrReview, PrReviewGuide, AnswerAgent, and
    // AutomationTriage executions never write a PR body, so appending the
    // backlink there would contradict that worker's read-only/decision-only
    // mandate. This mirrors the `prompt_addendum_to_prepend` kind-gate
    // above.
    let origin_pr_backlink = followup_pr_backlink_for_work_item(work_item, &execution.repo_remote_url)?;
    let origin_pr_backlink = match crate::worker_setup::worker_kind_for_execution(&execution.kind) {
        crate::worker_setup::WorkerKind::Standard => origin_pr_backlink,
        crate::worker_setup::WorkerKind::Reviewer
        | crate::worker_setup::WorkerKind::ReviewGuide
        | crate::worker_setup::WorkerKind::Triage
        | crate::worker_setup::WorkerKind::Progression
        | crate::worker_setup::WorkerKind::AnswerAgent => None,
    };
    let WorkerSpawnOpts {
        review_signal_checks,
        editorial_enabled,
        max_embed_diff_lines,
        automation_outcome_proposals_seam_enabled,
        run_done_proposals_seam_enabled,
        worker_terminal_protocol,
        bazel_workspace,
        repo_guidance,
        omit_review_repo_guidance,
        remote_workspace,
        experiment_arms,
        feature_flags,
        restore_in_turn_polling,
        disable_native_command_waiting,
        delta_diff_source,
    } = editorial_opts;
    let batch_member = if execution.kind == ExecutionKind::PrReview {
        work_db
            .review_batch_member_for_execution(&execution.id)
            .map_err(|error| anyhow::anyhow!("loading review batch member for spawn: {error}"))?
    } else {
        None
    };
    // For any project-scoped task (the synthetic `kind = 'design'`
    // task and ordinary `project_task` rows alike), the richer
    // brief — what the project is for, what its goal is — lives
    // on the parent project rather than on the task row. Look it
    // up at spawn time so the worker prompt is always anchored on
    // the current project state, not whatever was copied at
    // create time.
    let parent_project = match work_item {
        WorkItem::Task(task) | WorkItem::Chore(task) => task
            .project_id
            .as_deref()
            .and_then(|project_id| work_db.get_project(project_id).ok()),
        _ => None,
    };
    // For revision_implementation executions with a merge-conflict
    // provenance, look up the linked attempt by the id embedded in
    // created_via (format: "merge-conflict:<crz_id>") so
    // compose_revision_directive can inject the conflict fragment.
    let conflict_attempt = if execution.kind == ExecutionKind::RevisionImplementation {
        work_item_created_via(work_item)
            .and_then(|cv| cv.strip_prefix("merge-conflict:"))
            .and_then(|id| work_db.get_conflict_resolution(id).ok().flatten())
    } else {
        None
    };
    // merge_order forward-port stamping (direction 2): when this is a
    // conflict-resolution revision whose parent has a `merge_order` sibling
    // that already merged, name that sibling in the brief so the worker
    // preserves its surfaces. Keyed on the review-cycle root (the in-review
    // parent), since the merge_order edge is on the original sibling task, not
    // this revision row. Fail-open: a lookup error just omits the clause (the
    // generic preservation rule + the deletion tripwire still apply).
    let merge_order_preservation: Vec<String> = if conflict_attempt.is_some() {
        let root = work_db.review_cycle_root_id(&execution.work_item_id);
        match work_db.merge_order_merged_siblings(&root) {
            Ok(siblings) => render_merge_order_preservation_lines(&siblings),
            Err(err) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    error = %format!("{err:#}"),
                    "merge_order: merged-sibling lookup failed for forward-port brief; omitting sibling clause",
                );
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    // For ci_remediation executions (retrigger-kind only after Phase 5),
    // look up the active attempt so the prompt can show the failing checks.
    //
    // For revision_implementation executions with a ci-fix provenance,
    // look up the linked attempt by the id embedded in created_via
    // (format: "ci-fix:<crm_id>") so compose_revision_directive can
    // inject the CI remediation fragment.
    let ci_attempt = if execution.kind == ExecutionKind::CiRemediation {
        work_db
            .active_ci_remediation_for_work_item(&execution.work_item_id)
            .ok()
            .flatten()
    } else if execution.kind == ExecutionKind::RevisionImplementation {
        work_item_created_via(work_item)
            .and_then(|cv| cv.strip_prefix("ci-fix:"))
            .and_then(|id| work_db.get_ci_remediation(id).ok().flatten())
    } else {
        None
    };
    let main_red_resume = execution.kind == ExecutionKind::RevisionImplementation
        && work_db
            .resolved_main_red_wait_for_resume_execution(&execution.id)
            .ok()
            .flatten()
            .is_some_and(|wait| wait.resolved_main_sha.is_some());
    // Fetch the product before composing the prompt so we can pass
    // editorial_rules, dispatch_preamble, and design_guidance into
    // compose_execution_prompt. Derived via `WorkItem::product_id()` — which
    // covers every variant, not just Task/Chore — so a `ProductDesign`
    // execution (whose work item IS the product) resolves its own product
    // row instead of silently losing it to a `_ => None` fallthrough. A DB
    // error reading the row propagates via `?` rather than being swallowed
    // into "no product": a genuine read failure must be loud, never
    // rendered as an empty preamble/guidance block.
    let product = work_db.get_product(work_item.product_id())?;
    // `default_model` / `default_driver` / `editorial_rules` apply only to
    // Task/Chore executions. They determine the model, driver, and
    // PR-surface rules for ordinary work-item executions; Product-/
    // Project-scoped runs must not inherit them. Only `dispatch_preamble`
    // and `design_guidance` reach every execution kind on the product.
    let is_task_or_chore = matches!(work_item, WorkItem::Task(_) | WorkItem::Chore(_));
    let product_editorial_rules = if is_task_or_chore {
        product.as_ref().and_then(|p| p.editorial_rules.clone())
    } else {
        None
    };
    let product_default_model = if is_task_or_chore {
        product.as_ref().and_then(|p| p.default_model.clone())
    } else {
        None
    };
    let product_default_driver = if is_task_or_chore {
        product.as_ref().and_then(|p| p.default_driver.clone())
    } else {
        None
    };
    let (allocated_driver, allocated_model) = if is_task_or_chore {
        work_db
            .refresh_execution_driver_decision(&execution.id)?
            .filter(|decision| {
                matches!(
                    decision.reason,
                    REASON_ALLOCATION
                        | REASON_ALLOCATION_OVERFLOW
                        | REASON_TRIAL
                        | REASON_CAPABILITY
                        | REASON_LEGACY_PERCENTAGE
                )
            })
            .map_or((None, None), |decision| (decision.driver, decision.model))
    } else {
        (None, None)
    };
    let product_dispatch_preamble = product
        .as_ref()
        .and_then(|p| p.dispatch_preamble.clone())
        .filter(|s| !s.is_empty());
    let product_design_guidance = product
        .as_ref()
        .and_then(|p| p.design_guidance.clone())
        .filter(|s| !s.is_empty());
    let (row_effort, row_model_override, row_driver, row_reasoning, row_design_reasoning_effort_xhigh) = match work_item
    {
        WorkItem::Task(task) | WorkItem::Chore(task) => (
            task.effort_level,
            task.model_override.clone(),
            task.driver.clone(),
            task.reasoning,
            task.design_reasoning_effort_xhigh,
        ),
        _ => (None, None, None, None, false),
    };
    let work_item_kind = work_item_task_kind_enum(work_item);
    let registry = crate::driver::DriverRegistry::default();
    // Single resolution point for review-pool dispatch policy — see
    // `pool_dispatch_policy_for_worker_id`'s doc comment. `None` for
    // main-pool and automation-pool workers, which dispatch on the row's
    // own `driver` column / allocated driver.
    let unpin_automation = work_db.unpin_automation_triage_enabled().unwrap_or(true);
    let pool_policy = batch_member
        .is_none()
        .then(|| pool_dispatch_policy_for_worker_id_with(worker_id, unpin_automation))
        .flatten();
    // Fail closed when persisted batch ownership and this execution disagree.
    // Legacy admission rejects live batches transactionally, but retain this
    // last safety check for older inconsistent rows or another producer that
    // violates that contract. Genuine legacy reviews without a live batch
    // still resolve their pool policy below.
    if execution.kind == ExecutionKind::PrReview && batch_member.is_none() {
        let live_batch_exists = work_db
            .review_batches_for_cycle_root(&execution.work_item_id)
            .map_err(|error| anyhow::anyhow!("checking for a live review batch before spawn: {error}"))?
            .into_iter()
            .any(|batch| {
                batch.phase == ReviewBatchPhase::PreMerge
                    && !matches!(batch.status, ReviewBatchStatus::Completed | ReviewBatchStatus::Failed)
            });
        if live_batch_exists {
            anyhow::bail!(
                "a live pre_merge batch already exists for work item {} \
                 but execution {} (pr_review) has no review batch member row; refusing to spawn rather than \
                 silently falling back to the legacy Claude pool",
                execution.work_item_id,
                execution.id
            );
        }
    }
    let effective_row_model_override = row_model_override.clone().or_else(|| {
        (allocated_driver.as_deref() == Some(boss_protocol::DRIVER_SLUG_OPENROUTER))
            .then_some(allocated_model.clone())
            .flatten()
    });
    let main_pool_params = MainPoolSpawnParams::builder()
        .execution(execution)
        .work_item(work_item)
        .maybe_work_item_kind(work_item_kind)
        .maybe_pool_policy(pool_policy)
        .maybe_row_effort(row_effort)
        .maybe_row_model_override(effective_row_model_override.as_deref())
        .maybe_row_driver(row_driver.as_deref())
        .maybe_row_reasoning(row_reasoning)
        .row_design_reasoning_effort_xhigh(row_design_reasoning_effort_xhigh)
        .maybe_product_default_model(product_default_model.as_deref())
        .maybe_product_default_driver(product_default_driver.as_deref())
        .maybe_allocated_driver(allocated_driver.as_deref())
        .unpin_automation_triage(unpin_automation)
        .build();
    let mut applicability_driver: Option<String> = None;
    let experiment_arms = if let Some(flags) = feature_flags.as_deref() {
        super::experiment_arms::resolve_launch_experiment_arms_with_driver(flags, work_db, execution, || {
            let driver = if execution.kind == ExecutionKind::PrReviewGuide {
                REVIEW_GUIDE_DRIVER.to_owned()
            } else if let Some(member) = batch_member.as_ref() {
                member.requested_driver.clone()
            } else {
                let config = resolve_main_pool_spawn_config(
                    &registry,
                    &main_pool_params,
                    false,
                    false,
                    &mut Default::default(),
                )?;
                config.driver
            };
            applicability_driver = Some(driver.clone());
            Ok::<_, anyhow::Error>(driver)
        })?
    } else {
        experiment_arms
    };
    let slim_project = experiment_arms.is_treated(crate::feature_flags::CONTAINING_PROJECT_SLIM_EXPERIMENT);
    let cleaned_work_item;
    let prompt_work_item = if slim_project {
        cleaned_work_item = super::project_context::without_engine_notes(work_item);
        &cleaned_work_item
    } else {
        work_item
    };
    let (evidence_arms, mut applications) = application::for_launch(
        work_db,
        &execution.id,
        &experiment_arms,
        remote_workspace && feature_flags.is_none() && experiment_arms.is_empty(),
    )?;
    let blocking_waits = experiment_arms.is_treated(crate::feature_flags::BLOCKING_WAITS_EXPERIMENT);
    let exploration_subagent = experiment_arms.is_treated(crate::feature_flags::EXPLORATION_SUBAGENT_EXPERIMENT);
    let ci_release = experiment_arms.is_treated(crate::feature_flags::FREE_WORKERS_DURING_CI_EXPERIMENT)
        && feature_flags
            .as_deref()
            .is_none_or(|flags| flags.is_enabled(crate::feature_flags::WORKER_CI_CONTINUATION_FLAG))
        && !experiment_arms.is_treated(crate::feature_flags::flags::ci_as_checkleft::KEY);
    let ci_release_root_item = if ci_release && execution.kind == ExecutionKind::RevisionImplementation {
        work_db
            .get_revision_chain_root_task_id(&execution.work_item_id)
            .filter(|root_id| root_id != &execution.work_item_id)
            .and_then(|root_id| work_db.get_work_item(&root_id).ok())
    } else {
        None
    };
    let ci_as_checkleft = experiment_arms.is_treated(crate::feature_flags::flags::ci_as_checkleft::KEY);
    let ci_fix_standard_tier_v2 = experiment_arms.is_treated(crate::feature_flags::CI_FIX_STANDARD_TIER_V2_EXPERIMENT);
    let review_fix_evidence_v1 = experiment_arms.is_treated(crate::feature_flags::REVIEW_FIX_EVIDENCE_V1_EXPERIMENT);
    let codex_reasoning_effort = experiment_arms.is_treated(crate::feature_flags::CODEX_REASONING_EFFORT_EXPERIMENT);
    // Load the PR template for editorial-rules prompt injection. Uses
    // `WorkItem::product_id()` (total over every variant) rather than a
    // Task/Chore-only match, so a Product-/Project-scoped execution (e.g.
    // `ProductDesign`) resolves its product's PR template set instead of
    // always loading an empty one.
    let pr_template_product_id = work_item.product_id();
    let pr_template_lease_id = execution.cube_lease_id.as_deref().unwrap_or("");
    let pr_template_set = if remote_workspace {
        crate::pr_template::PrTemplateSet::default()
    } else {
        crate::pr_template::load(pr_template_product_id, pr_template_lease_id, workspace_path)
    };
    // An `automation_triage` execution renders the triage
    // preamble (decision-marker contract + "do not do the work / do not
    // open a PR" guardrails) instead of the ordinary implementer prompt.
    // Its `work_item_id` is the automation id, so we read the automation
    // directly. If the automation vanished mid-flight, fall back to the
    // generic prompt so the worker at least has workspace context.
    //
    // Likewise, a `pr_review` execution renders the reviewer prompt
    // instead of the ordinary implementer prompt. Its `work_item_id` is
    // the producing task id, so we read the task to get the PR context.
    // If the task or its pr_url cannot be resolved, fall back to the
    // generic prompt (reviewer still gets workspace context but a weaker
    // framing — better than no spawn at all).
    // Baseline: the path `designated_output_kind` says this execution kind
    // should carry. Overridden to `None` below in the specific fallback
    // branches that degrade to the generic prompt without rendering it —
    // `compose_execution_prompt`'s own designated-kind branches (Followups /
    // PostmortemFollowups) always render unconditionally, so the baseline
    // holds for those; only the AutomationTriage/PrReview degraded paths
    // need an override.
    let mut embedded_output_path = designated_output_kind(execution, work_item)
        .map(|kind| crate::structured_output::default_path_string(&execution.id, kind));
    let bookmark_recovery = work_db.bookmark_recovery(&execution.id)?;
    let restore_report = work_db.execution_restore_report(&execution.id)?;
    let mut ci_build = false;
    let mut review_deferral = None;
    let prompt_text = if execution.kind == ExecutionKind::AutomationTriage {
        match work_db.get_automation(&execution.work_item_id) {
            Ok(Some(automation)) => {
                let product_name = work_db
                    .get_product(&automation.product_id)
                    .ok()
                    .flatten()
                    .map(|p| p.name)
                    .unwrap_or_else(|| automation.product_id.clone());
                // Best-effort: a failed sibling lookup degrades the
                // preamble to its pre-dedup form rather than costing the
                // spawn. The hard gate at create time still holds.
                let siblings = work_db
                    .list_automation_sibling_tasks(&automation.id)
                    .unwrap_or_else(|err| {
                        tracing::warn!(
                            execution_id = %execution.id,
                            automation_id = %automation.id,
                            ?err,
                            "could not load already-tracked tasks for the triage preamble; \
                             rendering without the dedup section",
                        );
                        Vec::new()
                    });
                // Layer-0 context injection (automation-duplicate-work
                // investigation, 2026-07-14, §4): gather in-flight and
                // recently-merged automation work for the WHOLE product —
                // across all automations, not just this one — so the agent
                // can decline a candidate that overlaps a sibling
                // automation's recent output. Failures here degrade to an
                // empty context rather than blocking the spawn.
                let since_epoch = boss_engine_utils::epoch_time::now_epoch_secs()
                    - crate::automation_triage::RECENTLY_MERGED_WINDOW_SECS;
                let open_tasks = work_db
                    .list_open_automation_tasks_for_product(&automation.product_id)
                    .unwrap_or_default();
                let merged_tasks = work_db
                    .list_recently_completed_automation_tasks_for_product(&automation.product_id, since_epoch)
                    .unwrap_or_default();
                let triage_context = crate::automation_triage::TriageContext::from_rows(open_tasks, merged_tasks);
                let prompt = crate::automation_triage::render_triage_preamble(
                    &automation,
                    &product_name,
                    &siblings,
                    &triage_context,
                    &crate::structured_output::default_path_string(&execution.id, StructuredOutputKind::TriageDecision),
                    automation_outcome_proposals_seam_enabled,
                );
                with_bazel_caching_rule(prompt)
            }
            other => {
                tracing::warn!(
                    execution_id = %execution.id,
                    automation_id = %execution.work_item_id,
                    resolved = ?other.as_ref().map(|o| o.is_some()),
                    "automation_triage execution could not resolve its automation; \
                     falling back to generic prompt",
                );
                embedded_output_path = None;
                compose_execution_prompt(
                    ExecutionPromptParams::builder()
                        .append_fix_commits(
                            feature_flags
                                .as_ref()
                                .is_none_or(|flags| flags.is_enabled(crate::feature_flags::APPEND_FIX_COMMITS_FLAG)),
                        )
                        .review_signal_checks(review_signal_checks)
                        .execution(execution)
                        .work_item(prompt_work_item)
                        .workspace_path(workspace_path)
                        .maybe_bookmark_recovery(bookmark_recovery.as_ref())
                        .maybe_restore_report(restore_report.as_ref())
                        .maybe_parent_project(parent_project.as_ref())
                        .maybe_slim_project_context(
                            super::project_context::for_launch(work_db, work_item, slim_project)?.as_deref(),
                        )
                        .maybe_cube_change_id(cube_change_id)
                        .maybe_conflict_attempt(conflict_attempt.as_ref())
                        .maybe_ci_attempt(ci_attempt.as_ref())
                        .maybe_editorial_rules(product_editorial_rules.as_ref())
                        .maybe_design_guidance(product_design_guidance.as_deref())
                        .pr_template_set(&pr_template_set)
                        .editorial_enabled(editorial_enabled)
                        .run_done_proposals_seam_enabled(run_done_proposals_seam_enabled)
                        .worker_terminal_protocol(worker_terminal_protocol)
                        .maybe_bazel_workspace(bazel_workspace)
                        .remote_workspace(remote_workspace)
                        .build(),
                )
            }
        }
    } else if execution.kind == ExecutionKind::PrReview {
        let review_pr_url = work_db.pr_url_for_review(work_item);
        let pr_url = review_pr_url.as_deref().unwrap_or_default();
        if pr_url.is_empty() {
            tracing::warn!(
                execution_id = %execution.id,
                work_item_id = %execution.work_item_id,
                "pr_review execution: producing task has no pr_url; \
                 falling back to generic prompt — review will lack PR context",
            );
            embedded_output_path = None;
            compose_execution_prompt(
                ExecutionPromptParams::builder()
                    .append_fix_commits(
                        feature_flags
                            .as_ref()
                            .is_none_or(|flags| flags.is_enabled(crate::feature_flags::APPEND_FIX_COMMITS_FLAG)),
                    )
                    .review_signal_checks(review_signal_checks)
                    .execution(execution)
                    .work_item(prompt_work_item)
                    .workspace_path(workspace_path)
                    .maybe_bookmark_recovery(bookmark_recovery.as_ref())
                    .maybe_restore_report(restore_report.as_ref())
                    .maybe_parent_project(parent_project.as_ref())
                    .maybe_slim_project_context(
                        super::project_context::for_launch(work_db, work_item, slim_project)?.as_deref(),
                    )
                    .maybe_cube_change_id(cube_change_id)
                    .maybe_conflict_attempt(conflict_attempt.as_ref())
                    .maybe_ci_attempt(ci_attempt.as_ref())
                    .maybe_editorial_rules(product_editorial_rules.as_ref())
                    .maybe_design_guidance(product_design_guidance.as_deref())
                    .pr_template_set(&pr_template_set)
                    .editorial_enabled(editorial_enabled)
                    .run_done_proposals_seam_enabled(run_done_proposals_seam_enabled)
                    .worker_terminal_protocol(worker_terminal_protocol)
                    .maybe_bazel_workspace(bazel_workspace)
                    .remote_workspace(remote_workspace)
                    .build(),
            )
        } else {
            // A member row existing is the same signal `finalize_pr_review_pass`
            // uses to take the batch branch unconditionally (it never falls
            // back to reading the legacy artifact once a member row exists).
            // So once we observe a member row here, the batch destination is
            // the ONLY delivery channel the finalizer will ever read for this
            // execution: falling back to the legacy prompt in that case would
            // render a prompt whose artifact/transcript delivery instructions
            // the finalizer is guaranteed to ignore, silently discarding a
            // review the worker actually completed. Fail the dispatch instead
            // so the execution surfaces as a real failure rather than a
            // reviewer that appears to succeed but whose report vanishes.
            let member_and_batch = match work_db.review_batch_member_for_execution(&execution.id) {
                Ok(Some(member)) => match work_db.review_batch(&member.batch_id) {
                    Ok(Some(batch)) => Some((member, batch)),
                    Ok(None) => {
                        anyhow::bail!(
                            "pr_review execution {} has review-batch member for batch {} but the batch row is \
                             missing; refusing to dispatch with the legacy prompt, which finalize_pr_review_pass \
                             would never read",
                            execution.id,
                            member.batch_id,
                        );
                    }
                    Err(err) => {
                        return Err(err).context(format!(
                            "loading review batch {} for execution {} member row; refusing to dispatch with the \
                             legacy prompt, which finalize_pr_review_pass would never read",
                            member.batch_id, execution.id,
                        ));
                    }
                },
                Ok(None) => None,
                Err(err) => {
                    return Err(err).context(format!(
                        "determining whether reviewer execution {} belongs to a review batch",
                        execution.id,
                    ));
                }
            };
            let solo_delta_target_sha = member_and_batch
                .as_ref()
                .filter(|(_, batch)| batch.single_reviewer)
                .map(|(_, batch)| batch.target_sha.clone());
            let parsed_repo_slug = git_utils::repo_slug::parse_github_slug(&execution.repo_remote_url);
            let reviewer_repo_slug = parsed_repo_slug.clone().unwrap_or_else(|| "<owner/repo>".to_owned());

            // Pre-fetch PR metadata so the reviewer starts with the full diff
            // context (base/head SHAs, changed files) rather than discovering
            // it turn-by-turn. Fail open on error — the URL-only prompt is
            // still functional.
            let mut pr_review_context = fetch_pr_review_context(pr_url).await;
            // 2026-07-01 revision-review experiment: tell the reviewer what
            // head SHA the PR was already reviewed up to, so a revision-
            // triggered pass can prioritise the delta. Resolved via the
            // review-cycle root (chain root for a revision, the task itself
            // otherwise) so the value reflects the PR's actual review
            // history rather than resetting for every fresh revision task
            // row — see `WorkDb::review_cycle_root_id`.
            let cycle_root_id = work_db.review_cycle_root_id(&execution.work_item_id);
            let remediation_diff_review_enabled = feature_flags
                .as_deref()
                .is_none_or(|flags| flags.is_enabled(crate::feature_flags::MERGE_INTENT_REMEDIATION_DIFF_REVIEW_FLAG));
            let target_sha_for_scope = member_and_batch
                .as_ref()
                .filter(|(_, batch)| !batch.explicit && batch.phase == boss_protocol::ReviewBatchPhase::PreMerge)
                .map(|(_, batch)| batch.target_sha.as_str())
                .or_else(|| {
                    member_and_batch
                        .is_none()
                        .then(|| pr_review_context.as_ref().map(|ctx| ctx.head_sha.as_str()))
                        .flatten()
                });
            let producing_id_for_scope = member_and_batch
                .as_ref()
                .and_then(|(_, batch)| batch.producing_work_item_id.as_deref());
            let remediation_review_scope = if remediation_diff_review_enabled {
                target_sha_for_scope.and_then(|target_sha| {
                    work_db
                        .active_merge_remediation_review_scope(
                            &cycle_root_id,
                            pr_url,
                            target_sha,
                            producing_id_for_scope,
                        )
                        .ok()
                        .flatten()
                })
            } else {
                None
            };
            let delta_review_approved_head = remediation_review_scope
                .as_ref()
                .map(|scope| scope.approved_head_sha.clone())
                .or_else(|| {
                    member_and_batch.as_ref().and_then(|(_, batch)| {
                        work_db
                            .active_delta_review_approved_head(&cycle_root_id, &batch.target_sha)
                            .ok()
                            .flatten()
                    })
                });
            let last_reviewed_sha = delta_review_approved_head.or_else(|| {
                work_db
                    .get_task_review_cycle_state(&cycle_root_id)
                    .ok()
                    .and_then(|(_, sha)| sha)
            });
            if let Some(ref mut ctx) = pr_review_context {
                ctx.last_reviewed_sha = last_reviewed_sha.clone();
            }
            if let Some(ref ctx) = pr_review_context {
                tracing::info!(
                    execution_id = %execution.id,
                    pr_url,
                    pr_number = ctx.pr_number,
                    head_sha = %ctx.head_sha,
                    changed_files = ctx.changed_files.len(),
                    last_reviewed_sha = ?ctx.last_reviewed_sha,
                    remediation_scoped = remediation_review_scope.is_some(),
                    "pr_review execution: pre-fetched PR metadata for reviewer context",
                );
            } else {
                tracing::warn!(
                    execution_id = %execution.id,
                    pr_url,
                    "pr_review execution: PR metadata fetch failed; reviewer will use URL-only prompt",
                );
            }
            let diff_plan = review_diff_fetch_plan(pr_url, batch_member.as_ref().map(|member| member.role));
            let diff_args: Vec<&str> = diff_plan.gh_args.iter().map(String::as_str).collect();
            let mut delta_diff_content: Option<String> = None;
            let mut delta_history_rewritten = false;
            let mut remediation_review_ctx: Option<crate::pr_review::RemediationReviewContext> = None;

            if pr_review_context.is_none()
                && remediation_review_scope.is_some()
                && let Some((_, batch)) = member_and_batch.as_ref()
                && let Ok(pr_number) = u64::try_from(batch.pr_number)
            {
                pr_review_context = Some(
                    crate::pr_review::PrReviewContext::builder()
                        .pr_number(pr_number)
                        .base_sha(batch.base_sha.clone())
                        .head_sha(batch.target_sha.clone())
                        .changed_files(batch.classification.changed_files.clone())
                        .maybe_last_reviewed_sha(last_reviewed_sha.clone())
                        .build(),
                );
            }

            if let Some(ref rem_scope) = remediation_review_scope {
                let fetched_rem_diff = match delta_diff_source.as_deref() {
                    Some(src) => {
                        src.fetch_remediation_diff(pr_url, &rem_scope.approved_head_sha, &rem_scope.target_sha)
                            .await
                    }
                    None => boss_engine_merge_intent_review::load_remediation_diff(
                        pr_url,
                        &rem_scope.approved_head_sha,
                        &rem_scope.target_sha,
                    )
                    .await
                    .ok(),
                };
                if let Some(rem_diff) = fetched_rem_diff {
                    let rem_ctx = crate::pr_review::RemediationReviewContext::builder()
                        .approved_head_sha(rem_scope.approved_head_sha.clone())
                        .target_sha(rem_scope.target_sha.clone())
                        .changed_files(rem_diff.changed_files.clone())
                        .maybe_approved_hunks_reference(
                            (!rem_diff.approved_hunks_reference.trim().is_empty())
                                .then(|| rem_diff.approved_hunks_reference.clone()),
                        )
                        .diff_computed(true)
                        .build();
                    let prompt_diff = rem_diff.rendered_prompt_diff();
                    if let Some(ref mut ctx) = pr_review_context {
                        ctx.changed_files = rem_diff.changed_files.clone();
                        ctx.boss_construct_refs.clear();
                        if !prompt_diff.is_empty() {
                            let diff_hits = crate::boss_construct_scan::scan_diff_added_lines(&prompt_diff);
                            ctx.boss_construct_refs
                                .extend(crate::boss_construct_scan::hit_lines(&diff_hits));
                        }
                        if solo_delta_target_sha.is_none() && !prompt_diff.is_empty() {
                            ctx.diff_content = crate::pr_review::bounded_review_diff(
                                &prompt_diff,
                                max_embed_diff_lines,
                                diff_plan.exclude_lockfiles,
                            );
                        }
                        ctx.remediation_review = Some(rem_ctx.clone());
                    }
                    if solo_delta_target_sha.is_some() && !prompt_diff.is_empty() {
                        let line_count = prompt_diff.lines().count() as u64;
                        if max_embed_diff_lines > 0 && line_count <= max_embed_diff_lines {
                            delta_diff_content = Some(prompt_diff);
                        }
                    }
                    remediation_review_ctx = Some(rem_ctx);
                } else {
                    let rem_ctx = crate::pr_review::RemediationReviewContext::builder()
                        .approved_head_sha(rem_scope.approved_head_sha.clone())
                        .target_sha(rem_scope.target_sha.clone())
                        .diff_computed(false)
                        .build();
                    let linear_fallback = if let Some(slug) = parsed_repo_slug.as_deref() {
                        let history = match delta_diff_source.as_deref() {
                            Some(src) => {
                                src.fetch_delta_history(slug, &rem_scope.approved_head_sha, &rem_scope.target_sha)
                                    .await
                            }
                            None => {
                                fetch_delta_history(slug, &rem_scope.approved_head_sha, &rem_scope.target_sha).await
                            }
                        };
                        if history == DeltaHistory::Linear {
                            match delta_diff_source.as_deref() {
                                Some(src) => {
                                    src.fetch_compare_diff(slug, &rem_scope.approved_head_sha, &rem_scope.target_sha)
                                        .await
                                }
                                None => {
                                    fetch_compare_diff(slug, &rem_scope.approved_head_sha, &rem_scope.target_sha).await
                                }
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(ref mut ctx) = pr_review_context {
                        ctx.boss_construct_refs.clear();
                        if let Some(ref diff) = linear_fallback {
                            let diff_hits = crate::boss_construct_scan::scan_diff_added_lines(diff);
                            ctx.boss_construct_refs
                                .extend(crate::boss_construct_scan::hit_lines(&diff_hits));
                            if solo_delta_target_sha.is_none() {
                                ctx.diff_content = crate::pr_review::bounded_review_diff(
                                    diff,
                                    max_embed_diff_lines,
                                    diff_plan.exclude_lockfiles,
                                );
                            }
                        }
                        ctx.remediation_review = Some(rem_ctx.clone());
                    }
                    if solo_delta_target_sha.is_some()
                        && let Some(diff) = linear_fallback
                    {
                        let line_count = diff.lines().count() as u64;
                        if max_embed_diff_lines > 0 && line_count <= max_embed_diff_lines {
                            delta_diff_content = Some(diff);
                        }
                    }
                    remediation_review_ctx = Some(rem_ctx);
                }
            } else if let Some(ref target_sha) = solo_delta_target_sha {
                if let (Some(slug), Some(last_sha)) = (
                    parsed_repo_slug.as_deref(),
                    last_reviewed_sha.as_deref().filter(|s| !s.is_empty()),
                ) && !target_sha.is_empty()
                    && last_sha != target_sha
                {
                    let history = match delta_diff_source.as_deref() {
                        Some(src) => src.fetch_delta_history(slug, last_sha, target_sha).await,
                        None => fetch_delta_history(slug, last_sha, target_sha).await,
                    };
                    delta_history_rewritten = history == DeltaHistory::Rewritten;
                    // A rebased, amended or main-merged head makes the compare
                    // diff wrong, so review the full PR diff instead.
                    let diff = if delta_history_rewritten {
                        match delta_diff_source.as_deref() {
                            Some(src) => src.fetch_pr_diff(pr_url).await,
                            None => fetch_pr_diff(pr_url, &diff_args).await,
                        }
                    } else {
                        match delta_diff_source.as_deref() {
                            Some(src) => src.fetch_compare_diff(slug, last_sha, target_sha).await,
                            None => fetch_compare_diff(slug, last_sha, target_sha).await,
                        }
                    };
                    if let Some(diff) = diff {
                        if let Some(ref mut ctx) = pr_review_context {
                            let diff_hits = crate::boss_construct_scan::scan_diff_added_lines(&diff);
                            ctx.boss_construct_refs
                                .extend(crate::boss_construct_scan::hit_lines(&diff_hits));
                        }
                        let line_count = diff.lines().count() as u64;
                        if max_embed_diff_lines > 0 && line_count <= max_embed_diff_lines {
                            tracing::info!(
                                execution_id = %execution.id,
                                pr_url,
                                last_sha,
                                target_sha,
                                line_count,
                                max_embed_diff_lines,
                                delta_history_rewritten,
                                "pr_review execution: embedding diff in solo re-reviewer prompt",
                            );
                            delta_diff_content = Some(diff);
                        } else {
                            tracing::debug!(
                                execution_id = %execution.id,
                                pr_url,
                                last_sha,
                                target_sha,
                                line_count,
                                max_embed_diff_lines,
                                "pr_review execution: diff too large to embed, or embedding disabled; \
                                 reviewer will fetch it",
                            );
                        }
                    }
                }
            } else if let Some(ref mut ctx) = pr_review_context
                && let Some(diff) = match delta_diff_source.as_deref() {
                    Some(src) => src.fetch_pr_diff(pr_url).await,
                    None => fetch_pr_diff(pr_url, &diff_args).await,
                }
            {
                // Mechanical assist for the agent-isms "Boss-construct
                // references" sub-rule: sweep the diff's added lines for bare
                // T<n>/P<n> tokens regardless of whether the diff ends up
                // embedded, so a large diff the reviewer fetches itself still
                // gets forced-disposition candidates.
                let diff_hits = crate::boss_construct_scan::scan_diff_added_lines(&diff);
                ctx.boss_construct_refs
                    .extend(crate::boss_construct_scan::hit_lines(&diff_hits));

                let line_count = diff.lines().count() as u64;
                if let Some(embedded) =
                    crate::pr_review::bounded_review_diff(&diff, max_embed_diff_lines, diff_plan.exclude_lockfiles)
                {
                    tracing::info!(
                        execution_id = %execution.id,
                        pr_url,
                        line_count,
                        max_embed_diff_lines,
                        "pr_review execution: embedding diff in reviewer prompt",
                    );
                    ctx.diff_content = Some(embedded);
                } else {
                    tracing::debug!(
                        execution_id = %execution.id,
                        pr_url,
                        line_count,
                        max_embed_diff_lines,
                        "pr_review execution: diff too large to embed, or \
                         embedding disabled; reviewer will fetch it",
                    );
                }
            }
            // Use the changed-file list (when available) to classify the review
            // scope accurately, instead of always defaulting to Code.
            let scope = match &pr_review_context {
                Some(ctx) => {
                    let files: Vec<&str> = ctx.changed_files.iter().map(String::as_str).collect();
                    crate::pr_review::classify_changed_files(&files)
                }
                None => crate::pr_review::ReviewScope::Code,
            };
            // The batch's cycle root (`execution.work_item_id` in the batch
            // path) is a revision's producing item collapsed for review-cycle
            // accounting — see `pr_transition::review_batch_input_from_metadata`.
            // Resolve the packet from the actual producing item (persisted as
            // `producing_work_item_id`) so a revision's review still sees the
            // revision ask and its own deferred-scope declarations, not just
            // the chain-root brief the root's own work item carries.
            let brief_work_item_id = member_and_batch
                .as_ref()
                .and_then(|(_, batch)| batch.producing_work_item_id.clone());
            let mut producing_item_load_error: Option<(String, String)> = None;
            let brief_work_item_owned = match brief_work_item_id {
                Some(ref id) if id != &execution.work_item_id => match work_db.get_work_item(id) {
                    Ok(item) => Some(item),
                    Err(err) => {
                        tracing::warn!(
                            execution_id = %execution.id,
                            producing_work_item_id = %id,
                            error = %err,
                            "pr_review: failed to load producing work item for revision brief; \
                             falling back to the batch's cycle-root work item and recording an \
                             unresolved brief input",
                        );
                        producing_item_load_error = Some((id.clone(), err.to_string()));
                        None
                    }
                },
                _ => None,
            };
            let brief_work_item = brief_work_item_owned.as_ref().unwrap_or(work_item);
            let mut review_brief =
                super::review_brief::assemble_review_brief_packet(work_db, brief_work_item, execution).await;
            review_deferral = review_brief.design_doc_deferred.clone();
            if let Some((id, err)) = producing_item_load_error {
                review_brief
                    .unresolved
                    .push(crate::pr_review::UnresolvedReviewInput::Brief {
                        reason: format!("revision ask for producing work item {id} could not be loaded: {err}"),
                    });
            }
            let report_destination = match member_and_batch {
                Some((member, batch)) => Some((
                    member.role,
                    batch.single_reviewer,
                    crate::pr_review::ReviewerReportDestination::builder()
                        .batch_id(batch.id)
                        .pr_url(batch.pr_url)
                        .target_sha(batch.target_sha)
                        .phase(batch.phase)
                        .body_path(crate::structured_output::default_path_string(
                            &execution.id,
                            StructuredOutputKind::ReviewResult,
                        ))
                        .build(),
                )),
                None => None,
            };
            let prompt = match report_destination.as_ref() {
                Some((ReviewBatchMemberRole::Supervisor, _, destination)) => {
                    render_batch_supervisor_prompt_with_remediation(
                        work_db,
                        &cycle_root_id,
                        &review_brief,
                        destination,
                        &reviewer_repo_slug,
                        remediation_review_ctx.as_ref(),
                    )?
                }
                Some((ReviewBatchMemberRole::PostMergeReviewer, _, destination)) => {
                    crate::pr_review::render_post_merge_reviewer_initial_prompt(
                        &review_brief,
                        destination,
                        scope,
                        &reviewer_repo_slug,
                        diff_plan
                            .embed_in_post_merge_prompt
                            .then(|| pr_review_context.as_ref()?.diff_content.as_deref())
                            .flatten(),
                    )
                }
                Some((_, true, destination)) => {
                    let prior_round = if remediation_review_ctx.is_some() {
                        None
                    } else {
                        match work_db.latest_prior_pre_merge_review_round(
                            &cycle_root_id,
                            &destination.pr_url,
                            Some(&destination.batch_id),
                        ) {
                            Ok(round) => round,
                            Err(err) => {
                                tracing::warn!(
                                    execution_id = %execution.id,
                                    batch_id = %destination.batch_id,
                                    cycle_root_id = %cycle_root_id,
                                    ?err,
                                    "pr_review execution: failed to load prior round findings for delta re-review brief",
                                );
                                None
                            }
                        }
                    };
                    let delta_ctx = crate::pr_review::DeltaRereviewContext::builder()
                        .maybe_prior_round(prior_round)
                        .maybe_delta_diff_content(delta_diff_content)
                        .history_rewritten(delta_history_rewritten)
                        .maybe_last_reviewed_sha(last_reviewed_sha)
                        .maybe_remediation_review(remediation_review_ctx)
                        .build();
                    crate::pr_review::render_delta_rereviewer_initial_prompt(
                        &review_brief,
                        destination,
                        scope,
                        pr_review_context.as_ref(),
                        &delta_ctx,
                        &reviewer_repo_slug,
                    )
                }
                Some((_, false, destination)) => crate::pr_review::render_batch_reviewer_initial_prompt(
                    &review_brief,
                    destination,
                    scope,
                    pr_review_context.as_ref(),
                    &reviewer_repo_slug,
                ),
                None => crate::pr_review::render_reviewer_initial_prompt(
                    &review_brief,
                    pr_url,
                    &crate::structured_output::default_path_string(&execution.id, StructuredOutputKind::ReviewResult),
                    scope,
                    pr_review_context.as_ref(),
                    &reviewer_repo_slug,
                ),
            };
            with_bazel_caching_rule(prompt)
        }
    } else if execution.kind == ExecutionKind::AnswerAgent {
        // An `answer_agent` execution renders the answer-agent prompt
        // (doc content, comment, thread history, reply instructions) instead
        // of the ordinary implementer prompt. Its `work_item_id` is the
        // comment id (see `WorkDb::create_answer_agent_execution`).
        append_effort_escalation_directive(with_bazel_caching_rule(
            compose_answer_agent_prompt(work_db, execution).await,
        ))
    } else if execution.kind == ExecutionKind::Progression {
        // Administrative unstick agent: no checkout, so the diagnosis packet
        // is the brief. Bookmark-recovery instructions do not apply.
        append_effort_escalation_directive(with_bazel_caching_rule(
            compose_progression_prompt(work_db, execution, workspace_path).await,
        ))
    } else if execution.kind == ExecutionKind::PrReviewGuide {
        // A `pr_review_guide` execution renders the review-guide prompt
        // (exact versioned template + embedded source packet) instead of
        // the ordinary implementer prompt. Its `work_item_id` is the
        // comparison id (see `WorkDb::create_pr_review_guide_execution`).
        let guide_format = boss_review_guide::GuideFormat::from_flag(
            feature_flags
                .as_deref()
                .is_none_or(|flags| flags.is_enabled(crate::feature_flags::REVIEW_GUIDE_CONCISE_FORMAT_FLAG)),
        );
        let prompt = compose_review_guide_prompt_in(
            guide_format,
            work_db,
            execution,
            workspace_path,
            slim_project,
            &mut applications,
        )?;
        // A guide run only reads source, so the concise format leaves out the
        // build-caching rule it has no use for.
        append_effort_escalation_directive(match guide_format {
            boss_review_guide::GuideFormat::Concise => prompt,
            boss_review_guide::GuideFormat::Previous => append_bazel_caching_rule(prompt),
        })
    } else {
        let review_finding_ids = work_db
            .assigned_review_finding_ids(&execution.id)
            .unwrap_or_else(|err| {
                tracing::warn!(
                    execution_id = %execution.id,
                    ?err,
                    "could not load assigned review finding ids for the worker prompt"
                );
                Vec::new()
            });
        let revision_parent_is_design = match work_item {
            WorkItem::Task(task) | WorkItem::Chore(task) if task.kind == TaskKind::Revision => {
                match task.parent_task_id.as_deref() {
                    Some(id) => {
                        matches!(work_db.get_work_item(id)?, WorkItem::Task(parent) | WorkItem::Chore(parent) if parent.kind == TaskKind::Design)
                    }
                    None => false,
                }
            }
            _ => false,
        };
        let review_fix_evidence = if !boss_review_fix_brief::is_review_finding_revision(&execution.kind, work_item) {
            if execution.kind == ExecutionKind::RevisionImplementation {
                application::decision(
                    &mut applications,
                    crate::feature_flags::REVIEW_FIX_EVIDENCE_V1_EXPERIMENT,
                    false,
                    None,
                    boss_review_fix_brief::ReviewFixFallbackReason::NotReviewFindingRevision.as_str(),
                );
            }
            None
        } else if review_fix_evidence_v1 {
            let recovered_work = bookmark_recovery.as_ref().is_some_and(|(_, has_work)| *has_work);
            match boss_review_fix_brief::gather_review_fix_evidence(
                boss_review_fix_brief::GatherReviewFixInput::builder()
                    .work_db(work_db)
                    .execution(execution)
                    .work_item(work_item)
                    .workspace_path(workspace_path)
                    .remote_workspace(remote_workspace)
                    .recovered_local_work(recovered_work)
                    .build(),
            ) {
                Ok(evidence) => {
                    application::decision(
                        &mut applications,
                        crate::feature_flags::REVIEW_FIX_EVIDENCE_V1_EXPERIMENT,
                        true,
                        Some("prompt"),
                        "",
                    );
                    Some(evidence)
                }
                Err(reason) => {
                    application::decision(
                        &mut applications,
                        crate::feature_flags::REVIEW_FIX_EVIDENCE_V1_EXPERIMENT,
                        false,
                        None,
                        reason.as_str(),
                    );
                    None
                }
            }
        } else {
            None
        };
        super::prompt::compose_execution_prompt_with_evidence(
            ExecutionPromptParams::builder()
                .append_fix_commits(
                    feature_flags
                        .as_ref()
                        .is_none_or(|flags| flags.is_enabled(crate::feature_flags::APPEND_FIX_COMMITS_FLAG)),
                )
                .main_red_resume(main_red_resume)
                .revision_parent_is_design(revision_parent_is_design)
                .project_plan_value_review(work_db.project_plan_value_review_enabled().unwrap_or(true))
                .project_plan_scope_review(work_db.project_plan_scope_review_enabled().unwrap_or(true))
                .project_plan_unrequested_scope_review(
                    work_db.project_plan_unrequested_scope_review_enabled().unwrap_or(true),
                )
                .project_plan_keep_approved_entries(
                    work_db.project_plan_keep_approved_entries_enabled().unwrap_or(true),
                )
                .review_signal_checks(review_signal_checks)
                .execution(execution)
                .work_item(prompt_work_item)
                .workspace_path(workspace_path)
                .maybe_bookmark_recovery(bookmark_recovery.as_ref())
                .maybe_restore_report(restore_report.as_ref())
                .maybe_parent_project(parent_project.as_ref())
                .maybe_slim_project_context(
                    super::project_context::for_launch(work_db, work_item, slim_project)?.as_deref(),
                )
                .maybe_cube_change_id(cube_change_id)
                .maybe_conflict_attempt(conflict_attempt.as_ref())
                .maybe_ci_attempt(ci_attempt.as_ref())
                .maybe_editorial_rules(product_editorial_rules.as_ref())
                .maybe_design_guidance(product_design_guidance.as_deref())
                .pr_template_set(&pr_template_set)
                .editorial_enabled(editorial_enabled)
                .run_done_proposals_seam_enabled(run_done_proposals_seam_enabled)
                .worker_terminal_protocol(worker_terminal_protocol)
                .merge_order_preservation(&merge_order_preservation)
                .maybe_bazel_workspace(bazel_workspace)
                .remote_workspace(remote_workspace)
                .ci_build_decision(&mut ci_build)
                .ci_as_checkleft(ci_as_checkleft)
                .ci_release(ci_release)
                .maybe_ci_release_root_item(ci_release_root_item.as_ref())
                .ci_retry_requires_repair(work_db.ci_retry_requires_repair_enabled().unwrap_or(true))
                .review_fix_evidence_v1(review_fix_evidence_v1)
                .maybe_review_fix_evidence(review_fix_evidence.as_ref())
                .review_finding_ids(review_finding_ids)
                .build(),
            &mut applications,
        )
    };
    if applications
        .get(crate::feature_flags::FREE_WORKERS_DURING_CI_EXPERIMENT)
        .is_some_and(crate::work::TreatmentApplication::is_applied)
    {
        work_db.opt_in_ci_continuation(&execution.id)?;
    } else {
        work_db.clear_ci_continuation_opt_in(&execution.id)?;
    }
    let prompt_text = if matches!(
        execution.kind,
        ExecutionKind::PrReviewGuide | ExecutionKind::Progression
    ) {
        prompt_text
    } else {
        let bookmark_instructions = crate::execution_bookmark_recovery::worker_instructions();
        let (opening, rest) = prompt_text.split_once('\n').unwrap_or((&prompt_text, ""));
        format!("{opening}\n\n{bookmark_instructions}{rest}")
    };
    let prompt_text = if execution.kind == ExecutionKind::RevisionImplementation {
        format!(
            "{prompt_text}\n\n{}",
            super::prompt::revision_conflict_notice(work_db, execution).unwrap_or_else(|error| {
                tracing::warn!(%error, "Could not load advisory revision conflict notice");
                String::new()
            })
        )
    } else {
        prompt_text
    };
    let prompt_text = if crate::worker_setup::worker_kind_for_execution(&execution.kind)
        == crate::worker_setup::WorkerKind::Standard
    {
        let related = work_db
            .list_related_open_questions(&execution.work_item_id)
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "Could not load related open owner questions");
                Vec::new()
            });
        format!(
            "{prompt_text}{}",
            crate::operator_question::related_open_questions_block(&related)
        )
    } else {
        prompt_text
    };
    let prompt_text = match origin_pr_backlink {
        Some(backlink) => format!(
            "{prompt_text}\n\n## Origin PR backlink\n\n\
             When writing this run's PR body, include the following backlink to the origin PR. \
             Compose it together with your summary and validation in the body file you pass to cube:\n\n\
             ```markdown\n{backlink}\n```\n"
        ),
        None => prompt_text,
    };
    let mut spawn_config = if execution.kind == ExecutionKind::PrReviewGuide {
        let config = resolve_review_guide_spawn_config(&registry, REVIEW_GUIDE_PROFILE)?;
        if let Ok(Some(attempt)) = work_db.pr_review_guide_attempt_for_execution(&execution.id)
            && let Err(error) = work_db.record_pr_review_guide_attempt_spawn_config(
                &attempt.id,
                &config.driver,
                &config.model,
                config.effort_value.unwrap_or_default(),
            )
        {
            tracing::warn!(
                execution_id = %execution.id,
                attempt_id = %attempt.id,
                ?error,
                "review_guide execution: could not record the resolved spawn config on its attempt",
            );
        }
        config
    } else {
        match batch_member.as_ref() {
            Some(member) => {
                let single_reviewer = work_db
                    .review_batch(&member.batch_id)?
                    .is_some_and(|batch| batch.single_reviewer);
                let config = resolve_batch_reviewer_spawn(
                    &registry,
                    member,
                    work_item_kind,
                    codex_review_sol::model_override(work_db, member)?,
                    single_reviewer,
                )?;
                if let Some(live_model) = crate::driver::live_agy_review_member_model(
                    member.requested_driver.as_str(),
                    member.role,
                    single_reviewer,
                ) && live_model != member.resolved_model
                {
                    work_db.record_unstarted_review_member_resolved_model(&member.id, live_model)?;
                }
                config
            }
            None => resolve_main_pool_spawn_config(
                &registry,
                &main_pool_params,
                ci_fix_standard_tier_v2,
                codex_reasoning_effort,
                &mut applications,
            )?,
        }
    };
    if let Some(applicability_driver) = applicability_driver.as_deref() {
        if applicability_driver != spawn_config.driver {
            tracing::error!(
                execution_id = %execution.id,
                applicability_driver,
                launched_driver = %spawn_config.driver,
                "experiment applicability driver differs from launched driver",
            );
        }
        debug_assert_eq!(
            applicability_driver,
            spawn_config.driver.as_str(),
            "driver used for experiment applicability must match the launched spawn_config.driver"
        );
    }

    // Carried to the dispatch site that stamps the launch record and the
    // `pane_spawned` event, so what is recorded is what was just composed.
    spawn_config.experiment_arms = Some(experiment_arms.encode());
    spawn_config.matched_experiments = Some(matched_experiment_predicates(
        &spawn_config.driver,
        &execution.kind,
        work_item_kind,
        work_item_created_via(work_item),
        main_pool_params.row_reasoning,
    ));

    tracing::info!(
        execution_id = %execution.id,
        driver = %spawn_config.driver,
        model = %spawn_config.model,
        driver_source = spawn_config.driver_source.as_str(),
        model_source = spawn_config.model_source.as_str(),
        effort_value = spawn_config.persisted_effort_value().unwrap_or("none"),
        effort_source = spawn_config.effort_source.as_str(),
        experiment_arms = spawn_config.experiment_arms.as_deref().unwrap_or(""),
        "resolved worker model/driver pair",
    );

    // Model/driver compatibility gate: fail closed before the pane spawns
    // when the resolved model does not belong to the resolved driver's
    // vocabulary. `resolve_spawn_config_in` now guarantees this invariant;
    // the independent gate deliberately remains as defence in depth so a
    // future resolver regression or hand-built config still fails closed
    // before any CLI is launched.
    //
    // `spawn_config.driver` was already validated against this same
    // `registry` by `resolve_spawn_config_in` above (it returns
    // `UnknownDriverError` and bails before reaching here on an
    // unregistered slug), so the lookup cannot fail.
    let resolved_driver = registry
        .get(&spawn_config.driver)
        .expect("slug validated by resolve_spawn_config_in");
    check_model_driver_compatibility(resolved_driver.descriptor(), &spawn_config.model)?;
    work_db.check_provider_before_launch(&execution.id, &spawn_config.driver)?;

    // Capability gate: fail closed before the pane spawns when the resolved
    // driver cannot satisfy the work-item kind's requirements. Products and
    // projects do not have a TaskKind; only Task/Chore rows are gated.
    if let Some(kind) = work_item_kind {
        let resolver = registry
            .resolver(&spawn_config.driver)
            .expect("slug validated by resolve_spawn_config_in");
        resolver
            .check_dispatch(kind, Some(&execution.kind))
            .map_err(|e| anyhow::anyhow!("capability gate: {e}"))?;
    }

    // Per-level prompt addendum lands at the very top of the file
    // (design §Q2: "concatenated to .claude/initial-prompt.txt
    // BEFORE the existing prompt body"). The existing task /
    // design / conflict-resolution framing must stay byte-identical
    // when the addendum is `None`.
    //
    // Implementation-only: the addendum tells the worker to plan files
    // it will touch and start editing. Restricted kinds (reviewer,
    // triage, answer-agent) are read-only or decision-only — prepending
    // that framing contradicts their mandate. Effort resolution is
    // unchanged (`spawn_config.prompt_addendum` still reflects the
    // level); this is the single prepend gate.
    // The long-command rule needs the resolved driver, so it is applied here
    // rather than with the rest of the composed brief.
    let prompt_text = super::prompt::with_blocking_waits_evidence(
        prompt_text,
        blocking_waits,
        &spawn_config.driver,
        &execution.kind,
        &mut applications,
    );
    let prompt_text = super::prompt::with_exploration_subagent_evidence(
        prompt_text,
        exploration_subagent,
        &spawn_config.driver,
        &execution.kind,
        remote_workspace,
        &mut applications,
    );
    let prompt_text = compact_build::apply(
        prompt_text,
        experiment_arms
            .is_treated(crate::feature_flags::flags::compact_build_output_v1::COMPACT_BUILD_OUTPUT_EXPERIMENT),
        &spawn_config.driver,
        workspace_path,
        execution,
        remote_workspace,
        &mut applications,
    );
    let prompt_text = match prompt_addendum_to_prepend(&execution.kind, spawn_config.prompt_addendum) {
        Some(addendum) => format!("{}\n\n{}", addendum, prompt_text),
        None => prompt_text,
    };

    // The repo's own `BOSS.md`, for the executions that receive it, sits
    // directly under the product dispatch preamble below. It is resolved
    // here, after every fallible step above, so that a slow or failing
    // GitHub read cannot be the reason a spawn is refused: `resolve_block`
    // never errors.
    let prompt_text = match crate::repo_guidance::resolve_block(
        repo_guidance.as_deref(),
        &execution.kind,
        product.as_ref(),
        &execution.id,
        omit_review_repo_guidance,
    )
    .await
    {
        Some(block) => crate::repo_guidance::prepend_to_prompt(&block, &prompt_text),
        None => prompt_text,
    };

    // Product dispatch preamble is prepended before the effort
    // addendum, with visible bracket markers so humans reading
    // transcripts know what was injected by the engine.
    // Empty / null preamble → today's behaviour, no change.
    let prompt_text = match product_dispatch_preamble {
        Some(preamble) => {
            format!(
                "[product-preamble]\n{}\n[/product-preamble]\n\n{}",
                preamble, prompt_text
            )
        }
        None => prompt_text,
    };

    // Select waiting guidance after assembly, before rewriting the Boss
    // invocation. Native wording takes precedence over both legacy policies.
    // Explicit opts flags cover remote spawns that leave `feature_flags` unset
    // so they do not enrol in experiments.
    let restore_in_turn_polling = restore_in_turn_polling
        || feature_flags
            .as_deref()
            .is_some_and(|flags| !flags.is_enabled(crate::feature_flags::END_TURN_WHILE_WAITING_FLAG));
    let waiting_options = crate::driver::LaunchOptions {
        restore_in_turn_polling,
        disable_native_command_waiting: disable_native_command_waiting
            || feature_flags
                .as_deref()
                .is_some_and(|flags| !flags.is_enabled(crate::feature_flags::NATIVE_COMMAND_WAITING_FLAG)),
        ..Default::default()
    };
    let prompt_text = crate::turn_end_wording::apply(&prompt_text, &waiting_options);

    // Normalize after every fragment, including the hash-pinned review-guide template.
    let prompt_text = prompt_with_boss_invocation(prompt_text, &spawn_config.driver, &execution.kind);

    Ok(ComposedWorkerSpawn::builder()
        .ci_build(ci_build)
        .prompt_text(prompt_text)
        .applications(applications)
        .maybe_evidence_arms(evidence_arms)
        .spawn_config(spawn_config)
        .maybe_embedded_output_path(embedded_output_path)
        .maybe_review_deferral(review_deferral)
        .build())
}

fn append_effort_escalation_directive(prompt: String) -> String {
    let mut out = prompt;
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&crate::worker_setup::effort_escalation_directive(
        boss_engine_worker_bin::WORKER_BOSS_INVOCATION,
    ));
    out
}

fn prompt_with_boss_invocation(prompt: String, driver: &str, kind: &ExecutionKind) -> String {
    let kind = crate::worker_setup::worker_kind_for_execution(kind);
    prompt.replace(
        boss_engine_worker_bin::WORKER_BOSS_INVOCATION,
        crate::worker_setup::worker_boss_invocation(driver, &kind),
    )
}

#[cfg(test)]
mod review_guide_profile_tests {
    //! Review-guide spawn profile tests: the fixed Astra profile.

    use super::*;
    use boss_work_db_test_support::WorkDbFixtures as _;

    #[test]
    fn resolve_review_guide_spawn_config_pins_codex_astra_medium() {
        let config =
            resolve_review_guide_spawn_config(&crate::driver::DriverRegistry::default(), REVIEW_GUIDE_PROFILE).unwrap();
        assert_eq!(config.driver, REVIEW_GUIDE_DRIVER);
        assert_eq!(config.model, "gpt-6-astra");
        assert_eq!(config.effort_value, Some("medium"));
        assert_eq!(config.effort_source, EffortResolutionSource::ReviewGuideProfile);
    }

    #[test]
    fn ensure_review_guide_profile_refuses_fallback_driver_model_or_effort() {
        let ok =
            resolve_review_guide_spawn_config(&crate::driver::DriverRegistry::default(), REVIEW_GUIDE_PROFILE).unwrap();
        ensure_review_guide_profile(&ok, REVIEW_GUIDE_PROFILE).unwrap();

        let mut wrong_driver = ok.clone();
        wrong_driver.driver = "claude".into();
        let error = ensure_review_guide_profile(&wrong_driver, REVIEW_GUIDE_PROFILE)
            .unwrap_err()
            .to_string();
        assert!(error.contains("resolved driver"), "{error}");
        assert!(error.contains("claude"), "{error}");

        let mut wrong_model = ok.clone();
        wrong_model.model = "gpt-5.1".into();
        let error = ensure_review_guide_profile(&wrong_model, REVIEW_GUIDE_PROFILE)
            .unwrap_err()
            .to_string();
        assert!(error.contains("resolved model"), "{error}");
        assert!(error.contains("gpt-5.1"), "{error}");

        let mut wrong_effort = ok.clone();
        wrong_effort.effort_value = Some("high");
        let error = ensure_review_guide_profile(&wrong_effort, REVIEW_GUIDE_PROFILE)
            .unwrap_err()
            .to_string();
        assert!(error.contains("effort value"), "{error}");
    }

    #[tokio::test]
    async fn paused_design_doc_read_defers_review_without_false_context() {
        let workspace = tempfile::tempdir().unwrap();
        let (_db_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let project = db
            .fixture_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(product.id.clone())
                    .name("review-guides")
                    .no_design_task(true)
                    .build(),
            )
            .unwrap();
        db.set_project_design_doc(boss_protocol::SetProjectDesignDocInput {
            project_id: project.id.clone(),
            unset: false,
            design_doc_path: Some("tools/boss/docs/designs/automatic-pr-review-guides.md".into()),
            design_doc_branch: Some("main".into()),
            design_doc_repo_remote_url: None,
        })
        .unwrap();
        let task = db
            .fixture_task(
                boss_protocol::CreateTaskInput::builder()
                    .product_id(product.id.clone())
                    .project_id(project.id.clone())
                    .name("Run durable Astra-high guide jobs")
                    .description("Implement a revision-aware broker.")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let pr_url = "https://github.com/org/repo/pull/42";
        let mut execution = WorkExecution::builder()
            .id("exec_review_paused")
            .work_item_id(task.id.clone())
            .kind(ExecutionKind::PrReview)
            .status(boss_protocol::ExecutionStatus::Running)
            .repo_remote_url("git@github.com:org/repo.git")
            .workspace_path("/tmp/workspace")
            .created_at("2026-05-15T00:00:00Z")
            .build();
        execution.pr_url = Some(pr_url.into());
        db.update_work_item(
            &task.id,
            boss_protocol::WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr_url.into()),
                ..Default::default()
            },
        )
        .unwrap();
        let work_item = db.get_work_item(&task.id).unwrap();

        let composed = boss_github::with_github_traffic_enabled_for_test(
            false,
            compose_worker_spawn(
                &db,
                "review-1",
                &execution,
                &work_item,
                workspace.path(),
                None,
                WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
            ),
        )
        .await
        .unwrap();

        let reason = composed
            .review_deferral
            .as_deref()
            .expect("paused design-doc read must defer the review");
        assert!(reason.contains("GitHub API traffic is paused"), "{reason}");
        assert!(
            composed.prompt_text.contains("Design doc section:** deferred"),
            "deferred review must not render an ordinary reviewer brief:\n{}",
            composed.prompt_text
        );
        assert!(
            !composed
                .prompt_text
                .contains("this work item has no project design-doc pointer"),
            "paused read must not claim the pointer is absent:\n{}",
            composed.prompt_text
        );
    }
}
